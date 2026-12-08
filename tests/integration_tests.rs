//! Integration tests for Fast Code Search
//!
//! These tests spin up real gRPC and HTTP servers, index test files,
//! and validate queries through both interfaces.

use anyhow::Result;
use fast_code_search::{
    search::{create_progress_broadcaster, IndexingProgress, SearchEngine},
    server::{
        create_server_with_engine,
        search_proto::{code_search_client::CodeSearchClient, IndexRequest, SearchRequest},
    },
    web::{create_router, AppState},
};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tempfile::TempDir;

/// Set every file under `dir` to a modification time a minute ago, so the
/// files are not racy (read within seconds of a write) and a reload trusts
/// their size and time, as it would for files nobody just edited.
fn age_files(dir: &std::path::Path) {
    let then = std::time::SystemTime::now() - Duration::from_secs(60);
    for entry in walkdir::WalkDir::new(dir).into_iter().flatten() {
        if entry.file_type().is_file() {
            std::fs::File::options()
                .write(true)
                .open(entry.path())
                .unwrap()
                .set_modified(then)
                .unwrap();
        }
    }
}
use tokio::net::TcpListener;
use tonic::transport::Server;

/// Test file content - Rust source with a searchable function
const RUST_TEST_FILE: &str = r#"
/// A sample function for testing search
fn find_me_in_search() {
    println!("Hello from test!");
}

pub struct TestStruct {
    pub name: String,
    pub value: i32,
}

impl TestStruct {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            value: 42,
        }
    }
}
"#;

/// Test file content - Python source
const PYTHON_TEST_FILE: &str = r#"
def search_target_function():
    """A Python function to find in search"""
    return "found me"

class SearchableClass:
    def __init__(self, name):
        self.name = name
    
    def greet(self):
        return f"Hello, {self.name}"
"#;

/// Test file content - JavaScript source
const JS_TEST_FILE: &str = r#"
function javascriptSearchTarget() {
    console.log("JS function for testing");
}

class JsTestClass {
    constructor(value) {
        this.value = value;
    }
    
    getValue() {
        return this.value;
    }
}

module.exports = { javascriptSearchTarget, JsTestClass };
"#;

/// Setup context containing server addresses and temp directory handle
struct TestContext {
    grpc_url: String,
    http_url: String,
    _temp_dir: TempDir, // Keep alive for test duration
}

/// Creates a temporary directory with test files, indexes them, and starts both servers.
/// Returns the gRPC and HTTP URLs along with the temp directory handle.
async fn setup_test_server() -> Result<TestContext> {
    // Create temp directory with test files
    let temp_dir = TempDir::new()?;

    std::fs::write(temp_dir.path().join("test_file.rs"), RUST_TEST_FILE)?;
    std::fs::write(temp_dir.path().join("test_file.py"), PYTHON_TEST_FILE)?;
    std::fs::write(temp_dir.path().join("test_file.js"), JS_TEST_FILE)?;

    // Create shared engine and index test files
    let engine: AppState = Arc::new(RwLock::new(SearchEngine::new()));
    {
        let mut eng = engine.write().unwrap();
        eng.index_file(temp_dir.path().join("test_file.rs"))?;
        eng.index_file(temp_dir.path().join("test_file.py"))?;
        eng.index_file(temp_dir.path().join("test_file.js"))?;
        eng.resolve_imports();
    }

    let progress = Arc::new(RwLock::new(IndexingProgress::default()));
    let progress_tx = create_progress_broadcaster();

    // Start gRPC server on random port
    let grpc_listener = TcpListener::bind("127.0.0.1:0").await?;
    let grpc_addr = grpc_listener.local_addr()?;
    let grpc_service = create_server_with_engine(engine.clone());

    tokio::spawn(async move {
        Server::builder()
            .add_service(grpc_service)
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(
                grpc_listener,
            ))
            .await
            .expect("gRPC server failed");
    });

    // Start HTTP server on random port
    let http_listener = TcpListener::bind("127.0.0.1:0").await?;
    let http_addr = http_listener.local_addr()?;
    let router = create_router(engine, progress, progress_tx, None);

    tokio::spawn(async move {
        axum::serve(http_listener, router)
            .await
            .expect("HTTP server failed");
    });

    // Allow servers to start
    tokio::time::sleep(Duration::from_millis(100)).await;

    Ok(TestContext {
        grpc_url: format!("http://{}", grpc_addr),
        http_url: format!("http://{}", http_addr),
        _temp_dir: temp_dir,
    })
}

// =============================================================================
// gRPC Tests
// =============================================================================

#[tokio::test]
async fn test_grpc_search_finds_rust_function() -> Result<()> {
    let ctx = setup_test_server().await?;

    let mut client = CodeSearchClient::connect(ctx.grpc_url).await?;

    let request = SearchRequest {
        query: "find_me_in_search".to_string(),
        max_results: 10,
        include_paths: vec![],
        exclude_paths: vec![],
        is_regex: false,
        symbols_only: false,
        ..Default::default()
    };

    let mut stream = client.search(request).await?.into_inner();

    let mut results = vec![];
    while let Some(result) = stream.message().await? {
        results.push(result);
    }

    assert!(!results.is_empty(), "Expected at least one search result");
    assert!(
        results[0].file_path.contains("test_file.rs"),
        "Expected result from test_file.rs, got: {}",
        results[0].file_path
    );
    assert!(
        results[0].content.contains("find_me_in_search"),
        "Expected content to contain query"
    );

    Ok(())
}

#[tokio::test]
async fn test_grpc_search_finds_python_function() -> Result<()> {
    let ctx = setup_test_server().await?;

    let mut client = CodeSearchClient::connect(ctx.grpc_url).await?;

    let request = SearchRequest {
        query: "search_target_function".to_string(),
        max_results: 10,
        include_paths: vec![],
        exclude_paths: vec![],
        is_regex: false,
        symbols_only: false,
        ..Default::default()
    };

    let mut stream = client.search(request).await?.into_inner();

    let mut results = vec![];
    while let Some(result) = stream.message().await? {
        results.push(result);
    }

    assert!(!results.is_empty(), "Expected at least one search result");
    assert!(
        results[0].file_path.contains("test_file.py"),
        "Expected result from test_file.py, got: {}",
        results[0].file_path
    );

    Ok(())
}

#[tokio::test]
async fn test_grpc_search_empty_query_returns_empty() -> Result<()> {
    let ctx = setup_test_server().await?;

    let mut client = CodeSearchClient::connect(ctx.grpc_url).await?;

    let request = SearchRequest {
        query: "".to_string(),
        max_results: 10,
        include_paths: vec![],
        exclude_paths: vec![],
        is_regex: false,
        symbols_only: false,
        ..Default::default()
    };

    let mut stream = client.search(request).await?.into_inner();

    let mut results = vec![];
    while let Some(result) = stream.message().await? {
        results.push(result);
    }

    assert!(results.is_empty(), "Expected no results for empty query");

    Ok(())
}

#[tokio::test]
async fn test_grpc_search_no_match_returns_empty() -> Result<()> {
    let ctx = setup_test_server().await?;

    let mut client = CodeSearchClient::connect(ctx.grpc_url).await?;

    let request = SearchRequest {
        query: "this_string_definitely_does_not_exist_xyz123".to_string(),
        max_results: 10,
        include_paths: vec![],
        exclude_paths: vec![],
        is_regex: false,
        symbols_only: false,
        ..Default::default()
    };

    let mut stream = client.search(request).await?.into_inner();

    let mut results = vec![];
    while let Some(result) = stream.message().await? {
        results.push(result);
    }

    assert!(
        results.is_empty(),
        "Expected no results for non-matching query"
    );

    Ok(())
}

/// Drain a gRPC search stream into a Vec.
async fn collect(
    req: SearchRequest,
    client: &mut CodeSearchClient<tonic::transport::Channel>,
) -> Result<Vec<fast_code_search::server::search_proto::SearchResult>> {
    let mut stream = client.search(req).await?.into_inner();
    let mut out = Vec::new();
    while let Some(r) = stream.message().await? {
        out.push(r);
    }
    Ok(out)
}

/// Roadmap 4.2: an unset max_results (proto3 zero) means the default page
/// of 50, not a single result; offset and rank are honoured; results carry
/// dependency_count and full-line offsets.
#[tokio::test]
async fn test_grpc_search_defaults_offset_and_fields() -> Result<()> {
    let ctx = setup_test_server().await?;
    let mut client = CodeSearchClient::connect(ctx.grpc_url).await?;

    // "def " matches several lines across the Python/JS fixtures.
    let all = collect(
        SearchRequest {
            query: "def ".to_string(),
            max_results: 0, // unset
            ..Default::default()
        },
        &mut client,
    )
    .await?;
    assert!(
        all.len() >= 2,
        "default page must not be clamped to 1: {}",
        all.len()
    );
    assert!(all.iter().all(|r| r.line_match_end >= r.line_match_start));

    let page1 = collect(
        SearchRequest {
            query: "def ".to_string(),
            max_results: 1,
            rank: "full".to_string(),
            ..Default::default()
        },
        &mut client,
    )
    .await?;
    let page2 = collect(
        SearchRequest {
            query: "def ".to_string(),
            max_results: 1,
            offset: 1,
            rank: "full".to_string(),
            ..Default::default()
        },
        &mut client,
    )
    .await?;
    assert_eq!(page1.len(), 1);
    assert_eq!(page2.len(), 1);
    let key = |r: &fast_code_search::server::search_proto::SearchResult| {
        (r.file_path.clone(), r.line_number)
    };
    assert_eq!(key(&page1[0]), key(&all[0]));
    assert_eq!(key(&page2[0]), key(&all[1]));
    Ok(())
}

#[tokio::test]
async fn test_grpc_index_request() -> Result<()> {
    let ctx = setup_test_server().await?;

    let mut client = CodeSearchClient::connect(ctx.grpc_url).await?;

    // Index the temp directory (already indexed, but this tests the RPC)
    let request = IndexRequest {
        paths: vec![ctx._temp_dir.path().to_string_lossy().to_string()],
    };

    let response = client.index(request).await?.into_inner();

    assert!(
        response.files_indexed > 0,
        "Expected at least one file to be indexed"
    );
    assert!(!response.message.is_empty(), "Expected a status message");

    Ok(())
}

/// Roadmap 1.10: the shipped server scopes the gRPC `Index` RPC to the
/// configured index roots, so a network client cannot index (and then read
/// back through /api/file) arbitrary host paths.
#[tokio::test]
async fn test_grpc_index_rejects_paths_outside_scope() -> Result<()> {
    use fast_code_search::server::create_server_with_engine_scoped;

    use fast_code_search::config::IndexerConfig;
    let inside = TempDir::new()?;
    let outside = TempDir::new()?;
    std::fs::write(inside.path().join("in.rs"), "fn inside_scope() {}\n")?;
    std::fs::create_dir_all(inside.path().join("node_modules"))?;
    std::fs::write(
        inside.path().join("node_modules/dep.rs"),
        "fn excluded_by_pattern() {}\n",
    )?;
    std::fs::write(outside.path().join("out.rs"), "fn outside_scope() {}\n")?;

    let engine: AppState = Arc::new(RwLock::new(SearchEngine::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let config = IndexerConfig {
        paths: vec![inside.path().to_string_lossy().to_string()],
        ..Default::default()
    };
    let service =
        fast_code_search::server::create_server_with_engine_config(engine.clone(), &config);
    let _ = create_server_with_engine_scoped; // still exported for library users
    tokio::spawn(async move {
        Server::builder()
            .add_service(service)
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .expect("gRPC server failed");
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut client = CodeSearchClient::connect(format!("http://{addr}")).await?;

    let err = client
        .index(IndexRequest {
            paths: vec![outside.path().to_string_lossy().to_string()],
        })
        .await
        .expect_err("out-of-scope path must be rejected");
    assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err:?}");
    assert!(engine.read().unwrap().search("outside_scope", 5).is_empty());

    let ok = client
        .index(IndexRequest {
            paths: vec![inside.path().to_string_lossy().to_string()],
        })
        .await?
        .into_inner();
    assert_eq!(
        ok.files_indexed, 1,
        "node_modules is excluded by the default patterns"
    );
    assert_eq!(engine.read().unwrap().search("inside_scope", 5).len(), 1);
    assert!(engine
        .read()
        .unwrap()
        .search("excluded_by_pattern", 5)
        .is_empty());
    Ok(())
}

// =============================================================================
// HTTP/REST Tests
// =============================================================================

#[tokio::test]
async fn test_http_search_finds_results() -> Result<()> {
    let ctx = setup_test_server().await?;

    let client = reqwest::Client::new();
    let response = client
        .get(format!("{}/api/search", ctx.http_url))
        .query(&[("q", "TestStruct")])
        .send()
        .await?;

    assert!(response.status().is_success(), "Expected 200 OK");

    let body: serde_json::Value = response.json().await?;

    assert!(
        body["total_results"].as_u64().unwrap() > 0,
        "Expected at least one result"
    );
    assert!(
        body["query"].as_str().unwrap() == "TestStruct",
        "Expected query to be echoed back"
    );
    assert!(
        !body["results"].as_array().unwrap().is_empty(),
        "Expected results array to have items"
    );

    Ok(())
}

/// Roadmap 3.6: `/api/search` pages with `offset`, reports `total_matches`
/// and derives `has_more` from it; regex and symbol searches report ranking
/// info too.
#[tokio::test]
async fn test_http_search_offset_paging_and_totals() -> Result<()> {
    let ctx = setup_test_server().await?;
    let client = reqwest::Client::new();
    let get = |q: &[(&str, &str)]| {
        client
            .get(format!("{}/api/search", ctx.http_url))
            .query(q)
            .send()
    };

    let all: serde_json::Value = get(&[("q", "def "), ("max", "100")]).await?.json().await?;
    let total = all["total_matches"].as_u64().expect("total_matches") as usize;
    assert!(total >= 2, "need at least two matches for paging: {all}");
    assert!(!all["has_more"].as_bool().unwrap());
    assert!(!all["truncated_by_budget"].as_bool().unwrap());
    let all_keys: Vec<String> = all["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| format!("{}:{}", r["file_path"], r["line_number"]))
        .collect();

    let p1: serde_json::Value = get(&[("q", "def "), ("max", "1")]).await?.json().await?;
    assert_eq!(p1["offset"].as_u64().unwrap(), 0);
    assert!(p1["has_more"].as_bool().unwrap());
    let p2: serde_json::Value = get(&[("q", "def "), ("max", "1"), ("offset", "1")])
        .await?
        .json()
        .await?;
    assert_eq!(p2["offset"].as_u64().unwrap(), 1);
    let k = |v: &serde_json::Value| {
        format!(
            "{}:{}",
            v["results"][0]["file_path"], v["results"][0]["line_number"]
        )
    };
    assert_eq!(k(&p1), all_keys[0]);
    assert_eq!(k(&p2), all_keys[1]);
    let far: serde_json::Value = get(&[("q", "def "), ("max", "5"), ("offset", "1000")])
        .await?
        .json()
        .await?;
    assert_eq!(far["total_results"].as_u64().unwrap(), 0);
    assert!(!far["has_more"].as_bool().unwrap());

    // Regex and symbol modes now carry ranking info.
    let rx: serde_json::Value = get(&[("q", "def\\s+\\w+"), ("regex", "true")])
        .await?
        .json()
        .await?;
    assert!(rx["rank_mode"].is_string(), "{rx}");
    assert!(rx["total_matches"].is_number(), "{rx}");
    let sy: serde_json::Value = get(&[("q", "TestStruct"), ("symbols", "true")])
        .await?
        .json()
        .await?;
    assert!(sy["total_matches"].is_number(), "{sy}");
    Ok(())
}

/// Roadmap 4.8: a malformed query parameter gets the same JSON error
/// envelope as every other API error, not axum's plain-text rejection.
#[tokio::test]
async fn test_http_bad_query_param_is_json_error() -> Result<()> {
    let ctx = setup_test_server().await?;
    let resp = reqwest::Client::new()
        .get(format!("{}/api/search", ctx.http_url))
        .query(&[("q", "x"), ("max", "abc")])
        .send()
        .await?;
    assert_eq!(resp.status(), 400);
    let ct = resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()?
        .to_string();
    assert!(ct.starts_with("application/json"), "{ct}");
    let body: serde_json::Value = resp.json().await?;
    assert!(body["error"].as_str().unwrap().contains("max"), "{body}");
    Ok(())
}

/// Roadmap 4.6/4.9: `/api/diagnostics` reports the configured paths when
/// the router was built with a config, and `force_refresh` is accepted.
#[tokio::test]
async fn test_http_diagnostics_reports_real_config() -> Result<()> {
    use fast_code_search::config::IndexerConfig;
    use fast_code_search::web::{create_router_with_options, RouterOptions};

    let temp = TempDir::new()?;
    std::fs::write(temp.path().join("d.rs"), "fn diag_token() {}\n")?;
    let engine: AppState = Arc::new(RwLock::new(SearchEngine::new()));
    engine
        .write()
        .unwrap()
        .index_file(temp.path().join("d.rs"))?;
    let progress = Arc::new(RwLock::new(IndexingProgress::default()));
    let progress_tx = create_progress_broadcaster();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let opts = RouterOptions {
        indexer_config: Some(IndexerConfig {
            paths: vec![temp.path().to_string_lossy().to_string()],
            watch: true,
            ..Default::default()
        }),
        ..Default::default()
    };
    let router = create_router_with_options(engine, progress, progress_tx, None, &opts);
    tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("HTTP server failed");
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    let client = reqwest::Client::new();
    for force in ["false", "true"] {
        let resp = client
            .get(format!("http://{addr}/api/diagnostics"))
            .query(&[("force_refresh", force), ("sample_count", "3")])
            .send()
            .await?;
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await?;
        let paths = body["config"]["indexed_paths"].as_array().unwrap();
        assert_eq!(paths.len(), 1);
        assert!(paths[0]
            .as_str()
            .unwrap()
            .contains(&*temp.path().to_string_lossy()));
        assert_eq!(body["config"]["watch_enabled"], true);
        assert_eq!(body["index"]["num_files"].as_u64().unwrap(), 1);
        let exts = body["index"]["files_by_extension"].as_array().unwrap();
        assert!(exts.iter().any(|e| e["extension"] == "rs"), "{body}");
    }
    Ok(())
}

/// Roadmap 7: the REST API understands the query syntax and the explicit
/// case/word parameters override the in-query switches.
#[tokio::test]
async fn test_http_query_syntax() -> Result<()> {
    let ctx = setup_test_server().await?;
    let client = reqwest::Client::new();
    let get = |q: Vec<(&str, &str)>| {
        client
            .get(format!("{}/api/search", ctx.http_url))
            .query(&q)
            .send()
    };
    let files = |v: &serde_json::Value| -> Vec<String> {
        let mut f: Vec<String> = v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                r["file_path"]
                    .as_str()
                    .unwrap()
                    .rsplit('/')
                    .next()
                    .unwrap()
                    .to_string()
            })
            .collect();
        f.sort();
        f.dedup();
        f
    };
    // "def " appears in the Python and JS fixtures; lang: narrows it.
    let py: serde_json::Value = get(vec![("q", "def lang:python")]).await?.json().await?;
    assert_eq!(files(&py), vec!["test_file.py"]);
    let not_py: serde_json::Value = get(vec![("q", "def -lang:python")]).await?.json().await?;
    assert!(
        !files(&not_py).contains(&"test_file.py".to_string()),
        "{not_py}"
    );
    // case=true parameter: "TESTSTRUCT" no longer matches "TestStruct"
    let ci: serde_json::Value = get(vec![("q", "TESTSTRUCT")]).await?.json().await?;
    assert!(ci["total_matches"].as_u64().unwrap() > 0);
    let cs: serde_json::Value = get(vec![("q", "TESTSTRUCT"), ("case", "true")])
        .await?
        .json()
        .await?;
    assert_eq!(cs["total_matches"].as_u64().unwrap(), 0, "{cs}");
    Ok(())
}

/// Roadmap 4.4: `/api/ready` reports readiness (200 once an index can
/// serve), `/metrics` exposes request counters and index gauges in the
/// Prometheus text format.
#[tokio::test]
async fn test_http_ready_and_metrics() -> Result<()> {
    let ctx = setup_test_server().await?;
    let client = reqwest::Client::new();

    let ready = client
        .get(format!("{}/api/ready", ctx.http_url))
        .send()
        .await?;
    assert_eq!(ready.status(), 200, "3 files indexed, no build running");
    let body: serde_json::Value = ready.json().await?;
    assert_eq!(body["ready"], true);
    assert_eq!(body["num_files"].as_u64().unwrap(), 3);

    // One search, then the counters must reflect it.
    client
        .get(format!("{}/api/search", ctx.http_url))
        .query(&[("q", "TestStruct")])
        .send()
        .await?;
    client
        .get(format!("{}/api/search", ctx.http_url))
        .query(&[("q", "(unclosed"), ("regex", "true")])
        .send()
        .await?;
    let metrics = client
        .get(format!("{}/metrics", ctx.http_url))
        .send()
        .await?;
    assert_eq!(metrics.status(), 200);
    assert!(metrics
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("text/plain"));
    let text = metrics.text().await?;
    assert!(text.contains("fcs_search_requests_total 2"), "{text}");
    assert!(
        text.contains("fcs_search_errors_total{reason=\"client\"} 1"),
        "{text}"
    );
    assert!(
        text.contains("fcs_search_duration_seconds_count 2"),
        "{text}"
    );
    assert!(text.contains("fcs_index_files 3"), "{text}");
    assert!(text.contains("fcs_ready 1"), "{text}");
    Ok(())
}

/// Roadmap 4.3: beyond `max_concurrent_searches` a search is refused with
/// 503 + Retry-After instead of queueing on the blocking pool.
#[tokio::test]
async fn test_http_search_concurrency_limit() -> Result<()> {
    use fast_code_search::web::{create_router_with_options, RouterOptions};

    let engine: AppState = Arc::new(RwLock::new(SearchEngine::new()));
    let progress = Arc::new(RwLock::new(IndexingProgress::default()));
    let progress_tx = create_progress_broadcaster();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let opts = RouterOptions {
        max_concurrent_searches: 0,
        ..Default::default()
    };
    let router = create_router_with_options(engine, progress, progress_tx, None, &opts);
    tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("HTTP server failed");
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    let resp = reqwest::Client::new()
        .get(format!("http://{addr}/api/search"))
        .query(&[("q", "anything")])
        .send()
        .await?;
    assert_eq!(resp.status(), 503);
    assert_eq!(resp.headers().get("retry-after").unwrap(), "1");
    let body: serde_json::Value = resp.json().await?;
    assert!(
        body["error"].as_str().unwrap().contains("concurrent"),
        "{body}"
    );
    Ok(())
}

/// `/ui-config.js` hands the pages the server's theme settings before they
/// paint (static/theme.js reads `window.FCS_UI`).
#[tokio::test]
async fn test_http_ui_config_script() -> Result<()> {
    use fast_code_search::config::UiTheme;
    use fast_code_search::web::{create_router_with_options, RouterOptions, UiSettings};

    let engine: AppState = Arc::new(RwLock::new(SearchEngine::new()));
    let progress = Arc::new(RwLock::new(IndexingProgress::default()));
    let progress_tx = create_progress_broadcaster();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let opts = RouterOptions {
        ui_settings: UiSettings {
            default_theme: UiTheme::CorporateDark,
            theme_picker: false,
            ..UiSettings::default()
        },
        ..Default::default()
    };
    let router = create_router_with_options(engine, progress, progress_tx, None, &opts);
    tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("HTTP server failed");
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    let resp = reqwest::get(format!("http://{addr}/ui-config.js")).await?;
    assert_eq!(resp.status(), 200);
    let content_type = resp.headers()["content-type"].to_str()?.to_string();
    assert!(
        content_type.starts_with("application/javascript"),
        "{content_type}"
    );
    let body = resp.text().await?;
    assert_eq!(
        body.trim(),
        r#"window.FCS_UI = {"default_theme":"corporate-dark","theme_picker":false,"max_page_size":1000,"max_context_lines":10,"max_line_bytes":500};"#
    );
    Ok(())
}

/// Roadmap 1.9: `/api/context` must cap the window and never overflow.
/// `context=usize::MAX` used to compute `match_idx + context + 1` (a panic in
/// debug builds, a wrapped index in release) and could otherwise return the
/// whole file through the "lightweight" endpoint.
#[tokio::test]
async fn test_http_context_caps_window_and_survives_overflow() -> Result<()> {
    let ctx = setup_test_server().await?;
    let client = reqwest::Client::new();

    // Discover an indexed file path via search.
    let body: serde_json::Value = client
        .get(format!("{}/api/search", ctx.http_url))
        .query(&[("q", "TestStruct")])
        .send()
        .await?
        .json()
        .await?;
    let file = body["results"][0]["file_path"]
        .as_str()
        .unwrap()
        .to_string();

    let response = client
        .get(format!("{}/api/context", ctx.http_url))
        .query(&[
            ("file", file.as_str()),
            ("line", "1"),
            ("context", &usize::MAX.to_string()),
        ])
        .send()
        .await?;
    assert_eq!(response.status(), 200, "overflowing context must not fail");
    let body: serde_json::Value = response.json().await?;
    let n = body["lines"].as_array().unwrap().len();
    assert!(n <= 401, "window must be capped (got {n} lines)");
    assert_eq!(body["start_line"].as_u64().unwrap(), 1);
    Ok(())
}

/// Roadmap 1.9: a pathological regex is rejected at compile time by the
/// configured size limit and surfaces as a 400 JSON error, not a multi-hundred
/// megabyte compilation on the search thread.
#[tokio::test]
async fn test_http_regex_size_limit_returns_400() -> Result<()> {
    let ctx = setup_test_server().await?;
    let client = reqwest::Client::new();
    let response = client
        .get(format!("{}/api/search", ctx.http_url))
        .query(&[("q", "(a{1000}){1000}"), ("regex", "true")])
        .send()
        .await?;
    assert_eq!(response.status(), 400, "oversized regex must be rejected");
    let body: serde_json::Value = response.json().await?;
    assert!(
        body["error"].as_str().unwrap_or("").contains("regex"),
        "error body should mention the regex: {body}"
    );
    Ok(())
}

#[tokio::test]
async fn test_http_search_empty_query() -> Result<()> {
    let ctx = setup_test_server().await?;

    let client = reqwest::Client::new();
    let response = client
        .get(format!("{}/api/search", ctx.http_url))
        .query(&[("q", "")])
        .send()
        .await?;

    assert!(response.status().is_success(), "Expected 200 OK");

    let body: serde_json::Value = response.json().await?;

    assert_eq!(
        body["total_results"].as_u64().unwrap(),
        0,
        "Expected zero results for empty query"
    );

    Ok(())
}

#[tokio::test]
async fn test_http_search_javascript() -> Result<()> {
    let ctx = setup_test_server().await?;

    let client = reqwest::Client::new();
    let response = client
        .get(format!("{}/api/search", ctx.http_url))
        .query(&[("q", "javascriptSearchTarget")])
        .send()
        .await?;

    assert!(response.status().is_success());

    let body: serde_json::Value = response.json().await?;

    let results = body["results"].as_array().unwrap();
    assert!(!results.is_empty(), "Expected at least one JS result");
    assert!(
        results[0]["file_path"]
            .as_str()
            .unwrap()
            .contains("test_file.js"),
        "Expected result from test_file.js"
    );

    Ok(())
}

#[tokio::test]
async fn test_http_stats_endpoint() -> Result<()> {
    let ctx = setup_test_server().await?;

    let client = reqwest::Client::new();
    let response = client
        .get(format!("{}/api/stats", ctx.http_url))
        .send()
        .await?;

    assert!(response.status().is_success(), "Expected 200 OK");

    let body: serde_json::Value = response.json().await?;

    assert!(
        body["num_files"].as_u64().unwrap() >= 3,
        "Expected at least 3 indexed files"
    );
    assert!(
        body["num_trigrams"].as_u64().unwrap() > 0,
        "Expected trigrams to be indexed"
    );

    Ok(())
}

#[tokio::test]
async fn test_http_health_endpoint() -> Result<()> {
    let ctx = setup_test_server().await?;

    let client = reqwest::Client::new();
    let response = client
        .get(format!("{}/api/health", ctx.http_url))
        .send()
        .await?;

    assert!(response.status().is_success(), "Expected 200 OK");

    let body: serde_json::Value = response.json().await?;

    assert_eq!(
        body["status"].as_str().unwrap(),
        "healthy",
        "Expected healthy status"
    );
    assert!(body["version"].as_str().is_some(), "Expected version field");

    Ok(())
}

#[tokio::test]
async fn test_http_status_endpoint() -> Result<()> {
    let ctx = setup_test_server().await?;

    let client = reqwest::Client::new();
    let response = client
        .get(format!("{}/api/status", ctx.http_url))
        .send()
        .await?;

    assert!(response.status().is_success(), "Expected 200 OK");

    let body: serde_json::Value = response.json().await?;

    // Status should indicate idle (not currently indexing)
    assert!(body["status"].as_str().is_some(), "Expected status field");
    assert!(
        body.get("is_indexing").is_some(),
        "Expected is_indexing field"
    );

    Ok(())
}

// =============================================================================
// Cross-language search tests
// =============================================================================

#[tokio::test]
async fn test_search_across_languages() -> Result<()> {
    let ctx = setup_test_server().await?;

    let client = reqwest::Client::new();

    // Search for "class" which appears in all three files
    let response = client
        .get(format!("{}/api/search", ctx.http_url))
        .query(&[("q", "class"), ("max", "20")])
        .send()
        .await?;

    assert!(response.status().is_success());

    let body: serde_json::Value = response.json().await?;
    let results = body["results"].as_array().unwrap();

    // Should find matches in multiple files
    let file_paths: Vec<&str> = results
        .iter()
        .map(|r| r["file_path"].as_str().unwrap())
        .collect();

    // Verify we got results from at least two different file types
    let has_rs = file_paths.iter().any(|p| p.ends_with(".rs"));
    let has_py = file_paths.iter().any(|p| p.ends_with(".py"));
    let has_js = file_paths.iter().any(|p| p.ends_with(".js"));
    let matched_types = [has_rs, has_py, has_js].iter().filter(|&&b| b).count();

    assert!(
        matched_types >= 2,
        "Expected results from at least two file types (rs/py/js), got: {:?}",
        file_paths
    );

    Ok(())
}

// =============================================================================
// Symbols-only search tests
// =============================================================================

#[tokio::test]
async fn test_http_search_symbols_only() -> Result<()> {
    let ctx = setup_test_server().await?;

    let client = reqwest::Client::new();

    // Search for "find_me" with symbols mode - should find the function
    let response = client
        .get(format!("{}/api/search", ctx.http_url))
        .query(&[("q", "find_me"), ("symbols", "true")])
        .send()
        .await?;

    assert!(response.status().is_success());

    let body: serde_json::Value = response.json().await?;
    let results = body["results"].as_array().unwrap();

    // Should find the function definition
    assert!(
        !results.is_empty(),
        "Expected at least one symbol match for 'find_me'"
    );

    // All results should be symbol definitions
    for result in results {
        assert_eq!(
            result["match_type"].as_str().unwrap(),
            "SYMBOL_DEFINITION",
            "Expected all results to be symbol definitions in symbols-only mode"
        );
    }

    Ok(())
}

#[tokio::test]
async fn test_http_search_symbols_only_no_text_match() -> Result<()> {
    let ctx = setup_test_server().await?;

    let client = reqwest::Client::new();

    // Search for "println" with symbols mode - should NOT find it (it's not a symbol name)
    let response = client
        .get(format!("{}/api/search", ctx.http_url))
        .query(&[("q", "println"), ("symbols", "true")])
        .send()
        .await?;

    assert!(response.status().is_success());

    let body: serde_json::Value = response.json().await?;

    assert_eq!(
        body["total_results"].as_u64().unwrap(),
        0,
        "Expected no results when searching for 'println' in symbols-only mode (it's not a symbol name)"
    );

    Ok(())
}

#[tokio::test]
async fn test_grpc_search_symbols_only() -> Result<()> {
    let ctx = setup_test_server().await?;

    let mut client = CodeSearchClient::connect(ctx.grpc_url).await?;

    // Search for a function name that exists in the test files
    let request = SearchRequest {
        query: "find_me".to_string(),
        max_results: 10,
        include_paths: vec![],
        exclude_paths: vec![],
        is_regex: false,
        symbols_only: true,
        ..Default::default()
    };

    let mut stream = client.search(request).await?.into_inner();

    let mut results = vec![];
    while let Some(result) = stream.message().await? {
        results.push(result);
    }

    // Should find the function definition
    assert!(
        !results.is_empty(),
        "Expected at least one symbol result for 'find_me'"
    );

    // All results should be symbol matches
    for result in &results {
        assert_eq!(
            result.match_type,
            1, // SYMBOL_DEFINITION
            "Expected all gRPC results to be symbol definitions"
        );
    }

    Ok(())
}

// =============================================================================
// Regex search tests
// =============================================================================

#[tokio::test]
async fn test_http_regex_search() -> Result<()> {
    let ctx = setup_test_server().await?;

    let client = reqwest::Client::new();

    // Search for a regex pattern matching function names
    let response = client
        .get(format!("{}/api/search", ctx.http_url))
        .query(&[("q", r"fn \w+"), ("regex", "true")])
        .send()
        .await?;

    assert!(response.status().is_success());

    let body: serde_json::Value = response.json().await?;
    let results = body["results"].as_array().unwrap();

    // Should find Rust function definitions
    assert!(
        !results.is_empty(),
        "Expected at least one result for regex pattern"
    );

    Ok(())
}

/// Review 1.8: an explicit `case=false` makes a regex search
/// case-insensitive (`(?i)`); the default and `case=true` stay
/// case-sensitive.
#[tokio::test]
async fn test_http_regex_honours_case_false() -> Result<()> {
    let ctx = setup_test_server().await?;
    let client = reqwest::Client::new();
    let count = |case: Option<&'static str>| {
        let client = client.clone();
        let url = format!("{}/api/search", ctx.http_url);
        async move {
            let mut params = vec![("q", "TESTSTRUCT"), ("regex", "true")];
            if let Some(c) = case {
                params.push(("case", c));
            }
            let response = client.get(url).query(&params).send().await?;
            assert!(response.status().is_success());
            let body: serde_json::Value = response.json().await?;
            Ok::<usize, anyhow::Error>(body["results"].as_array().unwrap().len())
        }
    };
    assert_eq!(count(None).await?, 0, "regex is case-sensitive by default");
    assert_eq!(count(Some("true")).await?, 0);
    let insensitive = count(Some("false")).await?;
    assert!(insensitive >= 2, "struct + impl lines, got {insensitive}");
    Ok(())
}

#[tokio::test]
async fn test_grpc_regex_search() -> Result<()> {
    let ctx = setup_test_server().await?;

    let mut client = CodeSearchClient::connect(ctx.grpc_url).await?;

    // Search for class definitions across languages
    let request = SearchRequest {
        query: r"class \w+".to_string(),
        max_results: 10,
        include_paths: vec![],
        exclude_paths: vec![],
        is_regex: true,
        symbols_only: false,
        ..Default::default()
    };

    let mut stream = client.search(request).await?.into_inner();

    let mut results = vec![];
    while let Some(result) = stream.message().await? {
        results.push(result);
    }

    // Should find class definitions in Python and JavaScript
    assert!(
        !results.is_empty(),
        "Expected at least one result for class regex pattern"
    );

    Ok(())
}

// =============================================================================
// Path filtering tests
// =============================================================================

#[tokio::test]
async fn test_http_search_with_include_filter() -> Result<()> {
    let ctx = setup_test_server().await?;

    let client = reqwest::Client::new();

    // Search only in Python files
    let response = client
        .get(format!("{}/api/search", ctx.http_url))
        .query(&[("q", "class"), ("include", "*.py")])
        .send()
        .await?;

    assert!(response.status().is_success());

    let body: serde_json::Value = response.json().await?;
    let results = body["results"].as_array().unwrap();

    // All results should be from .py files
    for result in results {
        let path = result["file_path"].as_str().unwrap();
        assert!(
            path.ends_with(".py"),
            "Expected only Python files, got: {}",
            path
        );
    }

    Ok(())
}

#[tokio::test]
async fn test_http_search_with_exclude_filter() -> Result<()> {
    let ctx = setup_test_server().await?;

    let client = reqwest::Client::new();

    // Search but exclude JavaScript files
    let response = client
        .get(format!("{}/api/search", ctx.http_url))
        .query(&[("q", "function"), ("exclude", "*.js")])
        .send()
        .await?;

    assert!(response.status().is_success());

    let body: serde_json::Value = response.json().await?;
    let results = body["results"].as_array().unwrap();

    // No results should be from .js files
    for result in results {
        let path = result["file_path"].as_str().unwrap();
        assert!(
            !path.ends_with(".js"),
            "Expected no JavaScript files, got: {}",
            path
        );
    }

    Ok(())
}

#[tokio::test]
async fn test_grpc_search_with_path_filters() -> Result<()> {
    let ctx = setup_test_server().await?;

    let mut client = CodeSearchClient::connect(ctx.grpc_url).await?;

    // Include only Rust files
    let request = SearchRequest {
        query: "struct".to_string(),
        max_results: 10,
        include_paths: vec!["*.rs".to_string()],
        exclude_paths: vec![],
        is_regex: false,
        symbols_only: false,
        ..Default::default()
    };

    let mut stream = client.search(request).await?.into_inner();

    let mut results = vec![];
    while let Some(result) = stream.message().await? {
        results.push(result);
    }

    // All results should be from .rs files
    for result in &results {
        assert!(
            result.file_path.ends_with(".rs"),
            "Expected only Rust files, got: {}",
            result.file_path
        );
    }

    Ok(())
}

// =============================================================================
// Max results limiting tests
// =============================================================================

#[tokio::test]
async fn test_http_search_max_results_limit() -> Result<()> {
    let ctx = setup_test_server().await?;

    let client = reqwest::Client::new();

    // Search with max results limit
    let response = client
        .get(format!("{}/api/search", ctx.http_url))
        .query(&[("q", "e"), ("max", "2")]) // 'e' should match many lines
        .send()
        .await?;

    assert!(response.status().is_success());

    let body: serde_json::Value = response.json().await?;
    let results = body["results"].as_array().unwrap();

    // Should respect max results limit
    assert!(
        results.len() <= 2,
        "Expected at most 2 results, got {}",
        results.len()
    );

    Ok(())
}

#[tokio::test]
async fn test_grpc_search_max_results_limit() -> Result<()> {
    let ctx = setup_test_server().await?;

    let mut client = CodeSearchClient::connect(ctx.grpc_url).await?;

    // Search with max results limit
    let request = SearchRequest {
        query: "e".to_string(), // Common character
        max_results: 3,
        include_paths: vec![],
        exclude_paths: vec![],
        is_regex: false,
        symbols_only: false,
        ..Default::default()
    };

    let mut stream = client.search(request).await?.into_inner();

    let mut results = vec![];
    while let Some(result) = stream.message().await? {
        results.push(result);
    }

    // Should respect max results limit
    assert!(
        results.len() <= 3,
        "Expected at most 3 results, got {}",
        results.len()
    );

    Ok(())
}

// =============================================================================
// Dependency tracking tests
// =============================================================================

#[tokio::test]
async fn test_http_dependencies_endpoint() -> Result<()> {
    let ctx = setup_test_server().await?;

    let client = reqwest::Client::new();

    // Query dependencies for a file
    let response = client
        .get(format!("{}/api/dependencies", ctx.http_url))
        .query(&[("file", "test_file.js")])
        .send()
        .await?;

    assert!(response.status().is_success());

    let body: serde_json::Value = response.json().await?;

    // Response should have expected structure
    assert!(body["file"].as_str().is_some());
    assert!(
        body["files"].as_array().is_some(),
        "Expected 'files' array in response"
    );
    assert!(
        body["count"].as_u64().is_some(),
        "Expected 'count' field in response"
    );

    Ok(())
}

#[tokio::test]
async fn test_http_dependents_endpoint() -> Result<()> {
    let ctx = setup_test_server().await?;

    let client = reqwest::Client::new();

    // Query dependents for a file
    let response = client
        .get(format!("{}/api/dependents", ctx.http_url))
        .query(&[("file", "test_file.py")])
        .send()
        .await?;

    assert!(response.status().is_success());

    let body: serde_json::Value = response.json().await?;

    // Response should have expected structure
    assert!(body["file"].as_str().is_some());
    assert!(
        body["files"].as_array().is_some(),
        "Expected 'files' array in response"
    );
    assert!(
        body["count"].as_u64().is_some(),
        "Expected 'count' field in response"
    );

    Ok(())
}

// =============================================================================
// Diagnostics and monitoring tests
// =============================================================================

#[tokio::test]
async fn test_http_diagnostics_endpoint() -> Result<()> {
    let ctx = setup_test_server().await?;

    let client = reqwest::Client::new();

    // Get diagnostics
    let response = client
        .get(format!("{}/api/diagnostics", ctx.http_url))
        .send()
        .await?;

    assert!(response.status().is_success());

    let body: serde_json::Value = response.json().await?;

    // Check for expected diagnostic fields based on KeywordDiagnosticsResponse struct
    // HealthStatus is an enum that serializes as a string ("healthy", "degraded", or "unhealthy")
    assert!(
        body["status"].as_str().is_some(),
        "Expected status string (HealthStatus enum) in diagnostics"
    );
    assert!(
        body["version"].as_str().is_some(),
        "Expected version string"
    );
    assert!(
        body["uptime_secs"].as_u64().is_some(),
        "Expected uptime_secs"
    );
    assert!(body["config"].is_object(), "Expected config object");
    assert!(
        body["index"].is_object(),
        "Expected index diagnostics object"
    );
    let memory: fast_code_search::search::MemoryBreakdown =
        serde_json::from_value(body["index"]["memory"].clone())?;
    assert!(
        memory.bytes("postings") > 0,
        "Expected a memory breakdown with posting lists: {memory:?}"
    );

    Ok(())
}

#[tokio::test]
async fn test_http_diagnostics_with_test_mode() -> Result<()> {
    let ctx = setup_test_server().await?;

    let client = reqwest::Client::new();

    // Get diagnostics with self-test enabled
    let response = client
        .get(format!("{}/api/diagnostics", ctx.http_url))
        .query(&[("test", "true")])
        .send()
        .await?;

    assert!(response.status().is_success());

    let body: serde_json::Value = response.json().await?;

    // Check for self-test results (self_tests is an array, test_summary is the summary)
    assert!(
        body["self_tests"].as_array().is_some(),
        "Expected self_tests array when test=true"
    );
    assert!(
        body["test_summary"].is_object(),
        "Expected test_summary object"
    );

    Ok(())
}

// =============================================================================
// Non-UTF-8 Encoding Transcoding Tests
// =============================================================================

#[tokio::test]
async fn test_index_latin1_file() -> Result<()> {
    // Create a temp dir with a Latin-1 encoded file
    let temp_dir = TempDir::new()?;

    // Write "café résumé" in Latin-1 encoding
    // café: 63 61 66 E9, space: 20, résumé: 72 E9 73 75 6D E9
    let latin1_bytes: &[u8] = &[
        0x63, 0x61, 0x66, 0xE9, 0x20, 0x72, 0xE9, 0x73, 0x75, 0x6D, 0xE9,
    ];
    let file_path = temp_dir.path().join("latin1_file.txt");
    std::fs::write(&file_path, latin1_bytes)?;

    // Index the file
    let engine: AppState = Arc::new(RwLock::new(SearchEngine::new()));
    {
        let mut eng = engine.write().unwrap();
        eng.index_file(&file_path)?;
    }

    // Search for content — the transcoded text should be searchable
    let eng = engine.read().unwrap();
    let results = eng.search("caf", 10);
    assert!(
        !results.is_empty(),
        "Expected Latin-1 transcoded file to be searchable"
    );

    Ok(())
}

#[tokio::test]
async fn test_index_utf16_le_file() -> Result<()> {
    let temp_dir = TempDir::new()?;

    // Write "Hello World" in UTF-16 LE with BOM
    let utf16le: &[u8] = &[
        0xFF, 0xFE, // BOM
        0x48, 0x00, // H
        0x65, 0x00, // e
        0x6C, 0x00, // l
        0x6C, 0x00, // l
        0x6F, 0x00, // o
        0x20, 0x00, // space
        0x57, 0x00, // W
        0x6F, 0x00, // o
        0x72, 0x00, // r
        0x6C, 0x00, // l
        0x64, 0x00, // d
    ];
    let file_path = temp_dir.path().join("utf16_file.txt");
    std::fs::write(&file_path, utf16le)?;

    let engine: AppState = Arc::new(RwLock::new(SearchEngine::new()));
    {
        let mut eng = engine.write().unwrap();
        eng.index_file(&file_path)?;
    }

    let eng = engine.read().unwrap();
    let results = eng.search("Hello World", 10);
    assert!(
        !results.is_empty(),
        "Expected UTF-16 LE transcoded file to be searchable"
    );

    Ok(())
}

#[tokio::test]
async fn test_index_shift_jis_file() -> Result<()> {
    let temp_dir = TempDir::new()?;

    // Encode a longer Japanese text in Shift-JIS for reliable detection
    let text = "日本語のテストです。これは日本語のテキストです。";
    let (encoded, _, _) = encoding_rs::SHIFT_JIS.encode(text);
    let file_path = temp_dir.path().join("shift_jis_file.txt");
    std::fs::write(&file_path, &*encoded)?;

    let engine: AppState = Arc::new(RwLock::new(SearchEngine::new()));
    {
        let mut eng = engine.write().unwrap();
        eng.index_file(&file_path)?;
    }

    let eng = engine.read().unwrap();
    let results = eng.search("日本語", 10);
    assert!(
        !results.is_empty(),
        "Expected Shift-JIS transcoded file to be searchable"
    );

    Ok(())
}

#[tokio::test]
async fn test_config_disable_transcoding() -> Result<()> {
    use fast_code_search::search::engine::PartialIndexedFile;

    let temp_dir = TempDir::new()?;

    // Write a Latin-1 file
    let latin1_bytes: &[u8] = &[0x63, 0x61, 0x66, 0xE9]; // "café"
    let file_path = temp_dir.path().join("latin1.txt");
    std::fs::write(&file_path, latin1_bytes)?;

    // With transcoding enabled, should succeed
    let result_enabled = PartialIndexedFile::process(&file_path, true, 0);
    assert!(
        result_enabled.is_some(),
        "Expected transcoding to succeed when enabled"
    );
    let (_, transcoded) = result_enabled.unwrap();
    assert!(
        transcoded,
        "Expected transcoded flag to be true for non-UTF-8 file"
    );

    // With transcoding disabled, should return None for non-UTF-8 files
    let result_disabled = PartialIndexedFile::process(&file_path, false, 0);
    assert!(
        result_disabled.is_none(),
        "Expected non-UTF-8 file to be skipped when transcoding disabled"
    );

    Ok(())
}

#[tokio::test]
async fn test_config_disable_symbols() -> Result<()> {
    use fast_code_search::search::{PartialIndexedFile, PreIndexedFile};
    use tempfile::TempDir;

    let temp_dir = TempDir::new()?;
    let file_path = temp_dir.path().join("test.rs");
    std::fs::write(
        &file_path,
        "pub fn my_function() { println!(\"hello\"); }\n",
    )?;

    // With symbols enabled (default), FileName symbol + parsed symbols should be present
    let (partial_enabled, _) = PartialIndexedFile::process(&file_path, false, 0).unwrap();
    let pre_enabled = PreIndexedFile::from_partial(partial_enabled, true);
    // At minimum the FileName symbol is always added
    assert!(
        !pre_enabled.symbols.is_empty(),
        "Expected symbols to be extracted when enable_symbols=true"
    );

    // With symbols disabled, only the FileName symbol should be present (no tree-sitter extraction)
    let (partial_disabled, _) = PartialIndexedFile::process(&file_path, false, 0).unwrap();
    let pre_disabled = PreIndexedFile::from_partial(partial_disabled, false);
    // FileName symbol is always added even when symbols are disabled
    assert_eq!(
        pre_disabled.symbols.len(),
        1,
        "Expected only the FileName symbol when enable_symbols=false"
    );
    // No imports resolved when symbols are disabled
    assert!(
        pre_disabled.imports.is_empty(),
        "Expected no imports when enable_symbols=false"
    );

    // Verify that SearchEngine.enable_symbols defaults to true
    let engine = fast_code_search::search::SearchEngine::new();
    assert!(
        engine.enable_symbols,
        "SearchEngine should have enable_symbols=true by default"
    );

    Ok(())
}

// =============================================================================
// Super Integration Test
//
// One comprehensive canary test that exercises the full system with a realistic
// multi-language, multi-directory corpus.  A unique sentinel token
// (CANARY_TOKEN) is planted in every file so we can count and filter results
// with confidence.
// =============================================================================

/// A token guaranteed to appear exactly once in each corpus file.
/// Searching for it must always return one match per file.
const CANARY_TOKEN: &str = "SUPER_CANARY_92f7e3b1";

/// src/auth.rs  – Rust authentication module
const CORPUS_AUTH_RS: &str = r#"
//! Authentication module (SUPER_CANARY_92f7e3b1)

pub struct AuthManager {
    secret: String,
}

impl AuthManager {
    pub fn new(secret: &str) -> Self {
        Self { secret: secret.to_string() }
    }

    pub fn authenticate(&self, token: &str) -> bool {
        token == self.secret
    }

    pub fn verify_token(&self, token: &str) -> Result<bool, String> {
        if token.is_empty() {
            return Err("empty token".into());
        }
        Ok(self.authenticate(token))
    }
}
"#;

/// src/database.rs  – Rust database module
const CORPUS_DATABASE_RS: &str = r#"
//! Database access layer (SUPER_CANARY_92f7e3b1)

pub struct DatabasePool {
    url: String,
    max_connections: usize,
}

impl DatabasePool {
    pub fn new(url: &str, max_connections: usize) -> Self {
        Self { url: url.to_string(), max_connections }
    }

    pub fn execute_query(&self, sql: &str) -> Vec<String> {
        // stub: return empty result set
        let _ = sql;
        vec![]
    }

    pub fn execute_sql_transaction(&self, statements: &[&str]) -> Result<(), String> {
        for stmt in statements {
            if stmt.is_empty() {
                return Err("empty statement".into());
            }
        }
        Ok(())
    }
}
"#;

/// src/main.rs  – Rust entry point
const CORPUS_MAIN_RS: &str = r#"
//! Application entry point (SUPER_CANARY_92f7e3b1)

mod auth;
mod database;

fn main() {
    let auth = auth::AuthManager::new("s3cr3t");
    let db   = database::DatabasePool::new("postgres://localhost/app", 10);
    println!("auth={} db={}", auth.authenticate("s3cr3t"), db.execute_query("SELECT 1").len());
}
"#;

/// lib/utils.py  – Python utilities
const CORPUS_UTILS_PY: &str = r#"
# Utility helpers (SUPER_CANARY_92f7e3b1)

def helper_calculate_hash(data: bytes) -> str:
    import hashlib
    return hashlib.sha256(data).hexdigest()

class UserValidator:
    def __init__(self, rules):
        self.rules = rules

    def validate(self, user):
        return all(rule(user) for rule in self.rules)
"#;

/// lib/models.py  – Python domain models
const CORPUS_MODELS_PY: &str = r#"
# Domain models (SUPER_CANARY_92f7e3b1)

class User:
    def __init__(self, name: str, email: str):
        self.name  = name
        self.email = email

    def display(self) -> str:
        return f"{self.name} <{self.email}>"

class Post:
    def __init__(self, title: str, body: str, author: 'User'):
        self.title  = title
        self.body   = body
        self.author = author
"#;

/// frontend/app.js  – JavaScript front-end
const CORPUS_APP_JS: &str = r#"
// Front-end application (SUPER_CANARY_92f7e3b1)

class AppController {
    constructor(config) {
        this.config = config;
    }

    renderDashboard(container) {
        container.innerHTML = '<h1>Dashboard</h1>';
    }

    fetchData(endpoint) {
        return fetch(endpoint).then(r => r.json());
    }
}

module.exports = { AppController };
"#;

/// tests/auth_test.rs  – Rust unit tests
const CORPUS_AUTH_TEST_RS: &str = r#"
//! Auth unit tests (SUPER_CANARY_92f7e3b1)

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_authenticate_valid() {
        let mgr = AuthManager::new("pass");
        assert!(mgr.authenticate("pass"));
    }

    #[test]
    fn test_authenticate_invalid() {
        let mgr = AuthManager::new("pass");
        assert!(!mgr.authenticate("wrong"));
    }
}
"#;

/// Helper: build the rich corpus under `root`, index it, and start servers.
/// Returns a `TestContext` pointing at both servers.
async fn setup_super_test_server() -> Result<TestContext> {
    let temp_dir = TempDir::new()?;
    let root = temp_dir.path();

    // Create directory layout
    std::fs::create_dir_all(root.join("src"))?;
    std::fs::create_dir_all(root.join("lib"))?;
    std::fs::create_dir_all(root.join("frontend"))?;
    std::fs::create_dir_all(root.join("tests"))?;

    // Write corpus files
    std::fs::write(root.join("src/auth.rs"), CORPUS_AUTH_RS)?;
    std::fs::write(root.join("src/database.rs"), CORPUS_DATABASE_RS)?;
    std::fs::write(root.join("src/main.rs"), CORPUS_MAIN_RS)?;
    std::fs::write(root.join("lib/utils.py"), CORPUS_UTILS_PY)?;
    std::fs::write(root.join("lib/models.py"), CORPUS_MODELS_PY)?;
    std::fs::write(root.join("frontend/app.js"), CORPUS_APP_JS)?;
    std::fs::write(root.join("tests/auth_test.rs"), CORPUS_AUTH_TEST_RS)?;

    // Index every file
    let engine: AppState = Arc::new(RwLock::new(SearchEngine::new()));
    {
        let mut eng = engine.write().unwrap();
        eng.index_file(root.join("src/auth.rs"))?;
        eng.index_file(root.join("src/database.rs"))?;
        eng.index_file(root.join("src/main.rs"))?;
        eng.index_file(root.join("lib/utils.py"))?;
        eng.index_file(root.join("lib/models.py"))?;
        eng.index_file(root.join("frontend/app.js"))?;
        eng.index_file(root.join("tests/auth_test.rs"))?;
        eng.resolve_imports();
    }

    let progress = Arc::new(RwLock::new(IndexingProgress::default()));
    let progress_tx = create_progress_broadcaster();

    // gRPC server
    let grpc_listener = TcpListener::bind("127.0.0.1:0").await?;
    let grpc_addr = grpc_listener.local_addr()?;
    let grpc_service = create_server_with_engine(engine.clone());
    tokio::spawn(async move {
        Server::builder()
            .add_service(grpc_service)
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(
                grpc_listener,
            ))
            .await
            .expect("gRPC server failed");
    });

    // HTTP server
    let http_listener = TcpListener::bind("127.0.0.1:0").await?;
    let http_addr = http_listener.local_addr()?;
    let router = create_router(engine, progress, progress_tx, None);
    tokio::spawn(async move {
        axum::serve(http_listener, router)
            .await
            .expect("HTTP server failed");
    });

    tokio::time::sleep(Duration::from_millis(100)).await;

    Ok(TestContext {
        grpc_url: format!("http://{}", grpc_addr),
        http_url: format!("http://{}", http_addr),
        _temp_dir: temp_dir,
    })
}

/// The one super integration test.
///
/// It exercises every major feature of the search engine end-to-end:
///   • Cross-language text search via gRPC and HTTP
///   • Symbol-only search (gRPC + HTTP)
///   • Regex search (gRPC + HTTP)
///   • Path include / exclude filtering (HTTP + gRPC)
///   • Max-results capping
///   • Canary-token coverage: every indexed file is reachable
///   • HTTP infrastructure endpoints: /health, /stats, /status, /diagnostics, /dependencies
///   • gRPC index RPC
///   • Negative cases: empty query, no-match query, symbol search for non-symbol
#[tokio::test]
async fn test_super_integration() -> Result<()> {
    let ctx = setup_super_test_server().await?;
    let http = reqwest::Client::new();

    // ── 1. Health endpoint ──────────────────────────────────────────────────
    {
        let body: serde_json::Value = http
            .get(format!("{}/api/health", ctx.http_url))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(body["status"].as_str().unwrap(), "healthy");
        assert!(body["version"].as_str().is_some(), "health.version missing");
    }

    // ── 2. Stats: all 7 files must be indexed ───────────────────────────────
    {
        let body: serde_json::Value = http
            .get(format!("{}/api/stats", ctx.http_url))
            .send()
            .await?
            .json()
            .await?;
        let num_files = body["num_files"].as_u64().unwrap();
        assert!(num_files >= 7, "Expected ≥7 indexed files, got {num_files}");
        assert!(
            body["num_trigrams"].as_u64().unwrap() > 0,
            "stats.num_trigrams must be > 0"
        );
    }

    // ── 3. Status endpoint is present and well-formed ───────────────────────
    {
        let body: serde_json::Value = http
            .get(format!("{}/api/status", ctx.http_url))
            .send()
            .await?
            .json()
            .await?;
        assert!(body["status"].as_str().is_some(), "status.status missing");
        assert!(
            body.get("is_indexing").is_some(),
            "status.is_indexing missing"
        );
    }

    // ── 4. Diagnostics (basic) ───────────────────────────────────────────────
    {
        let body: serde_json::Value = http
            .get(format!("{}/api/diagnostics", ctx.http_url))
            .send()
            .await?
            .json()
            .await?;
        assert!(body["status"].as_str().is_some());
        assert!(body["version"].as_str().is_some());
        assert!(body["uptime_secs"].as_u64().is_some());
        assert!(body["config"].is_object());
        assert!(body["index"].is_object());
    }

    // ── 5. Diagnostics with self-test ────────────────────────────────────────
    {
        let body: serde_json::Value = http
            .get(format!("{}/api/diagnostics", ctx.http_url))
            .query(&[("test", "true")])
            .send()
            .await?
            .json()
            .await?;
        assert!(
            body["self_tests"].as_array().is_some(),
            "diagnostics self_tests array missing"
        );
        assert!(
            body["test_summary"].is_object(),
            "diagnostics test_summary missing"
        );
    }

    // ── 6. CANARY search: token appears in every file ────────────────────────
    // HTTP – must return exactly 7 matches (one per file)
    {
        let body: serde_json::Value = http
            .get(format!("{}/api/search", ctx.http_url))
            .query(&[("q", CANARY_TOKEN), ("max", "50")])
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(
            body["query"].as_str().unwrap(),
            CANARY_TOKEN,
            "HTTP response must echo the query"
        );
        let total = body["total_results"].as_u64().unwrap();
        assert_eq!(
            total, 7,
            "Expected exactly 7 canary matches (one per file), got {total}"
        );
    }

    // ── 7. gRPC canary search ────────────────────────────────────────────────
    {
        let mut client = CodeSearchClient::connect(ctx.grpc_url.clone()).await?;
        let req = SearchRequest {
            query: CANARY_TOKEN.to_string(),
            max_results: 50,
            include_paths: vec![],
            exclude_paths: vec![],
            is_regex: false,
            symbols_only: false,
            ..Default::default()
        };
        let mut stream = client.search(req).await?.into_inner();
        let mut results = vec![];
        while let Some(r) = stream.message().await? {
            results.push(r);
        }
        assert_eq!(
            results.len(),
            7,
            "gRPC: expected 7 canary results, got {}",
            results.len()
        );
        // Every result must contain the token in its content
        for r in &results {
            assert!(
                r.content.contains(CANARY_TOKEN),
                "gRPC result content missing canary token: {}",
                r.content
            );
            assert!(r.score > 0.0, "Score must be positive");
        }
    }

    // ── 8. HTTP symbol-only search: AuthManager ──────────────────────────────
    // "AuthManager" is a struct/type definition – symbols mode must find it
    {
        let body: serde_json::Value = http
            .get(format!("{}/api/search", ctx.http_url))
            .query(&[("q", "AuthManager"), ("symbols", "true")])
            .send()
            .await?
            .json()
            .await?;
        let results = body["results"].as_array().unwrap();
        assert!(
            !results.is_empty(),
            "symbols search for 'AuthManager' must return at least one result"
        );
        for r in results {
            assert_eq!(
                r["match_type"].as_str().unwrap(),
                "SYMBOL_DEFINITION",
                "symbols-only mode must return SYMBOL_DEFINITION, got: {}",
                r["match_type"]
            );
        }
        // The top result must come from auth.rs (definition) or auth_test.rs (usage)
        let top_path = results[0]["file_path"].as_str().unwrap();
        assert!(
            top_path.contains("auth"),
            "Top symbol result should be from an auth file, got: {top_path}"
        );
    }

    // ── 9. gRPC symbol-only search: DatabasePool ────────────────────────────
    {
        let mut client = CodeSearchClient::connect(ctx.grpc_url.clone()).await?;
        let req = SearchRequest {
            query: "DatabasePool".to_string(),
            max_results: 10,
            include_paths: vec![],
            exclude_paths: vec![],
            is_regex: false,
            symbols_only: true,
            ..Default::default()
        };
        let mut stream_sym = client.search(req).await?.into_inner();
        let mut results = vec![];
        while let Some(r) = stream_sym.message().await? {
            results.push(r);
        }
        assert!(
            !results.is_empty(),
            "gRPC symbols search for 'DatabasePool' must hit"
        );
        for r in &results {
            assert_eq!(
                r.match_type, 1,
                "gRPC symbols result must be match_type 1 (SYMBOL_DEFINITION)"
            );
        }
    }

    // ── 10. HTTP: symbols mode must NOT find inline code ────────────────────
    // "execute_query" is a method body call – in symbols-only mode it should
    // appear only as a SYMBOL_DEFINITION, not as a plain text hit.
    // Searching for a string that's *only* in comments should return nothing.
    {
        let body: serde_json::Value = http
            .get(format!("{}/api/search", ctx.http_url))
            .query(&[("q", "stub: return empty"), ("symbols", "true")])
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(
            body["total_results"].as_u64().unwrap(),
            0,
            "Symbols-only search for inline comment text must return 0 results"
        );
    }

    // ── 11. HTTP regex search: Rust fn definitions ───────────────────────────
    {
        let body: serde_json::Value = http
            .get(format!("{}/api/search", ctx.http_url))
            .query(&[("q", r"pub fn \w+"), ("regex", "true"), ("max", "20")])
            .send()
            .await?
            .json()
            .await?;
        let results = body["results"].as_array().unwrap();
        assert!(
            !results.is_empty(),
            "Regex 'pub fn \\w+' must match Rust functions"
        );
        // All hits must be from Rust files
        for r in results {
            let path = r["file_path"].as_str().unwrap();
            assert!(
                path.ends_with(".rs"),
                "Regex 'pub fn' should only hit .rs files, got: {path}"
            );
        }
    }

    // ── 12. gRPC regex search: class definitions across languages ───────────
    {
        let mut client = CodeSearchClient::connect(ctx.grpc_url.clone()).await?;
        let req = SearchRequest {
            query: r"class \w+".to_string(),
            max_results: 20,
            include_paths: vec![],
            exclude_paths: vec![],
            is_regex: true,
            symbols_only: false,
            ..Default::default()
        };
        let mut stream_regex = client.search(req).await?.into_inner();
        let mut results = vec![];
        while let Some(r) = stream_regex.message().await? {
            results.push(r);
        }
        assert!(
            !results.is_empty(),
            "gRPC regex 'class \\w+' must find py/js classes"
        );
        let has_py = results.iter().any(|r| r.file_path.ends_with(".py"));
        let has_js = results.iter().any(|r| r.file_path.ends_with(".js"));
        assert!(has_py, "Regex class search must include Python files");
        assert!(has_js, "Regex class search must include JavaScript files");
    }

    // ── 13. HTTP include filter: only Rust files ─────────────────────────────
    {
        let body: serde_json::Value = http
            .get(format!("{}/api/search", ctx.http_url))
            .query(&[("q", CANARY_TOKEN), ("include", "*.rs"), ("max", "50")])
            .send()
            .await?
            .json()
            .await?;
        let results = body["results"].as_array().unwrap();
        assert!(
            !results.is_empty(),
            "include=*.rs must return at least one result"
        );
        for r in results {
            let path = r["file_path"].as_str().unwrap();
            assert!(
                path.ends_with(".rs"),
                "include=*.rs filter must exclude non-Rust files, got: {path}"
            );
        }
        // Should have found exactly 3 Rust files (auth.rs, database.rs, main.rs, auth_test.rs = 4)
        let count = body["total_results"].as_u64().unwrap();
        assert_eq!(
            count, 4,
            "include=*.rs must match exactly 4 Rust files, got {count}"
        );
    }

    // ── 14. HTTP exclude filter: omit test files ─────────────────────────────
    {
        let body: serde_json::Value = http
            .get(format!("{}/api/search", ctx.http_url))
            .query(&[("q", CANARY_TOKEN), ("exclude", "*/tests/*"), ("max", "50")])
            .send()
            .await?
            .json()
            .await?;
        let results = body["results"].as_array().unwrap();
        // After excluding tests/ we expect 6 results (7 - auth_test.rs)
        let count = body["total_results"].as_u64().unwrap();
        assert_eq!(
            count, 6,
            "exclude=*/tests/* must remove exactly 1 file (auth_test.rs), got {count}"
        );
        for r in results {
            let path = r["file_path"].as_str().unwrap();
            assert!(
                !path.contains("tests"),
                "excluded tests/ file appeared in results: {path}"
            );
        }
    }

    // ── 15. gRPC include filter: only Python files ───────────────────────────
    {
        let mut client = CodeSearchClient::connect(ctx.grpc_url.clone()).await?;
        let req = SearchRequest {
            query: CANARY_TOKEN.to_string(),
            max_results: 50,
            include_paths: vec!["*.py".to_string()],
            exclude_paths: vec![],
            is_regex: false,
            symbols_only: false,
            ..Default::default()
        };
        let mut stream_py = client.search(req).await?.into_inner();
        let mut results = vec![];
        while let Some(r) = stream_py.message().await? {
            results.push(r);
        }
        assert_eq!(
            results.len(),
            2,
            "gRPC include=*.py must return exactly 2 Python files, got {}",
            results.len()
        );
        for r in &results {
            assert!(
                r.file_path.ends_with(".py"),
                "gRPC include=*.py: non-Python file in results: {}",
                r.file_path
            );
        }
    }

    // ── 16. gRPC exclude filter: omit JavaScript ─────────────────────────────
    {
        let mut client = CodeSearchClient::connect(ctx.grpc_url.clone()).await?;
        let req = SearchRequest {
            query: CANARY_TOKEN.to_string(),
            max_results: 50,
            include_paths: vec![],
            exclude_paths: vec!["*.js".to_string()],
            is_regex: false,
            symbols_only: false,
            ..Default::default()
        };
        let mut stream_nojs = client.search(req).await?.into_inner();
        let mut results = vec![];
        while let Some(r) = stream_nojs.message().await? {
            results.push(r);
        }
        assert_eq!(
            results.len(),
            6,
            "gRPC exclude=*.js must return 6 results (7 - app.js), got {}",
            results.len()
        );
        for r in &results {
            assert!(
                !r.file_path.ends_with(".js"),
                "gRPC exclude=*.js: JS file still appeared: {}",
                r.file_path
            );
        }
    }

    // ── 17. Max-results capping ───────────────────────────────────────────────
    {
        let body: serde_json::Value = http
            .get(format!("{}/api/search", ctx.http_url))
            .query(&[("q", CANARY_TOKEN), ("max", "3")])
            .send()
            .await?
            .json()
            .await?;
        let returned = body["results"].as_array().unwrap().len();
        assert!(returned <= 3, "max=3 must cap results at 3, got {returned}");
    }

    // ── 18. gRPC max-results capping ─────────────────────────────────────────
    {
        let mut client = CodeSearchClient::connect(ctx.grpc_url.clone()).await?;
        let req = SearchRequest {
            query: CANARY_TOKEN.to_string(),
            max_results: 2,
            include_paths: vec![],
            exclude_paths: vec![],
            is_regex: false,
            symbols_only: false,
            ..Default::default()
        };
        let mut stream_max = client.search(req).await?.into_inner();
        let mut results = vec![];
        while let Some(r) = stream_max.message().await? {
            results.push(r);
        }
        assert!(
            results.len() <= 2,
            "gRPC max_results=2 must cap at 2, got {}",
            results.len()
        );
    }

    // ── 19. Empty query returns no results ────────────────────────────────────
    {
        let body: serde_json::Value = http
            .get(format!("{}/api/search", ctx.http_url))
            .query(&[("q", "")])
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(
            body["total_results"].as_u64().unwrap(),
            0,
            "Empty query must return 0 results"
        );
    }

    // ── 20. No-match query returns no results ─────────────────────────────────
    {
        let body: serde_json::Value = http
            .get(format!("{}/api/search", ctx.http_url))
            .query(&[("q", "xyzzy_NOTFOUND_42abc987")])
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(
            body["total_results"].as_u64().unwrap(),
            0,
            "Non-matching query must return 0 results"
        );
    }

    // ── 21. gRPC empty query returns empty stream ─────────────────────────────
    {
        let mut client = CodeSearchClient::connect(ctx.grpc_url.clone()).await?;
        let req = SearchRequest {
            query: "".to_string(),
            max_results: 10,
            include_paths: vec![],
            exclude_paths: vec![],
            is_regex: false,
            symbols_only: false,
            ..Default::default()
        };
        let mut stream_empty = client.search(req).await?.into_inner();
        let mut results = vec![];
        while let Some(r) = stream_empty.message().await? {
            results.push(r);
        }
        assert!(
            results.is_empty(),
            "gRPC empty query must return no results"
        );
    }

    // ── 22. gRPC index RPC ────────────────────────────────────────────────────
    {
        let mut client = CodeSearchClient::connect(ctx.grpc_url.clone()).await?;
        let req = IndexRequest {
            paths: vec![ctx._temp_dir.path().to_string_lossy().to_string()],
        };
        let response = client.index(req).await?.into_inner();
        assert!(
            response.files_indexed > 0,
            "gRPC IndexRequest must report >0 files indexed"
        );
        assert!(
            !response.message.is_empty(),
            "gRPC IndexResponse must have a message"
        );
    }

    // ── 23. Line-number accuracy ──────────────────────────────────────────────
    // "pub struct AuthManager" is on line 4 of CORPUS_AUTH_RS (1-based).
    {
        let body: serde_json::Value = http
            .get(format!("{}/api/search", ctx.http_url))
            .query(&[("q", "pub struct AuthManager")])
            .send()
            .await?
            .json()
            .await?;
        let results = body["results"].as_array().unwrap();
        assert!(!results.is_empty(), "Must find 'pub struct AuthManager'");
        let line = results[0]["line_number"].as_u64().unwrap();
        assert!(
            line > 0,
            "Line numbers must be 1-based and positive, got {line}"
        );
        // Line 4 in the source (comment, blank, blank, struct)
        assert_eq!(line, 4, "AuthManager struct must be on line 4, got {line}");
    }

    // ── 24. Match content is populated ────────────────────────────────────────
    {
        let body: serde_json::Value = http
            .get(format!("{}/api/search", ctx.http_url))
            .query(&[("q", "execute_sql_transaction")])
            .send()
            .await?
            .json()
            .await?;
        let results = body["results"].as_array().unwrap();
        assert!(!results.is_empty(), "Must find 'execute_sql_transaction'");
        let content = results[0]["content"].as_str().unwrap();
        assert!(
            content.contains("execute_sql_transaction"),
            "Result content must contain the matched term, got: {content}"
        );
        assert!(!content.is_empty(), "Result content must not be empty");
    }

    // ── 25. Dependencies endpoint ─────────────────────────────────────────────
    {
        let body: serde_json::Value = http
            .get(format!("{}/api/dependencies", ctx.http_url))
            .query(&[("file", "app.js")])
            .send()
            .await?
            .json()
            .await?;
        assert!(body["file"].as_str().is_some(), "dependencies.file missing");
        assert!(
            body["files"].as_array().is_some(),
            "dependencies.files missing"
        );
        assert!(
            body["count"].as_u64().is_some(),
            "dependencies.count missing"
        );
    }

    // ── 26. Dependents endpoint ───────────────────────────────────────────────
    {
        let body: serde_json::Value = http
            .get(format!("{}/api/dependents", ctx.http_url))
            .query(&[("file", "utils.py")])
            .send()
            .await?
            .json()
            .await?;
        assert!(body["file"].as_str().is_some(), "dependents.file missing");
        assert!(
            body["files"].as_array().is_some(),
            "dependents.files missing"
        );
        assert!(body["count"].as_u64().is_some(), "dependents.count missing");
    }

    // ── 27. Cross-language search ─────────────────────────────────────────────
    // "class" appears in Python and JavaScript files only
    {
        let body: serde_json::Value = http
            .get(format!("{}/api/search", ctx.http_url))
            .query(&[("q", "class"), ("max", "50")])
            .send()
            .await?
            .json()
            .await?;
        let results = body["results"].as_array().unwrap();
        let has_py = results
            .iter()
            .any(|r| r["file_path"].as_str().unwrap().ends_with(".py"));
        let has_js = results
            .iter()
            .any(|r| r["file_path"].as_str().unwrap().ends_with(".js"));
        assert!(
            has_py,
            "Cross-language 'class' search must return Python results"
        );
        assert!(
            has_js,
            "Cross-language 'class' search must return JS results"
        );
    }

    // ── 28. Symbol scoring boost: symbol definitions outrank plain text ───────
    // Searching "AuthManager" should rank auth.rs (struct definition) first
    {
        let body: serde_json::Value = http
            .get(format!("{}/api/search", ctx.http_url))
            .query(&[("q", "AuthManager"), ("max", "10")])
            .send()
            .await?
            .json()
            .await?;
        let results = body["results"].as_array().unwrap();
        assert!(!results.is_empty(), "Must find results for 'AuthManager'");
        // The top result should have a higher score than any non-symbol result
        let top_score = results[0]["score"].as_f64().unwrap();
        assert!(top_score > 0.0, "Top result score must be positive");
        // There must be a SYMBOL_DEFINITION in the top results
        let has_symbol = results
            .iter()
            .any(|r| r["match_type"].as_str().unwrap() == "SYMBOL_DEFINITION");
        assert!(
            has_symbol,
            "Results for 'AuthManager' must include at least one SYMBOL_DEFINITION"
        );
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Index correctness: reload remapping (2.1) and incremental updates (2.2)
// ---------------------------------------------------------------------------

/// 2.1: After a save/reload where one file became stale, the trigram doc ids
/// must be remapped so every remaining file's tokens still resolve to the
/// CORRECT file (regression: stale file shifted all later ids).
#[tokio::test]
async fn test_reload_remaps_trigram_ids_after_stale_file() -> Result<()> {
    use fast_code_search::config::IndexerConfig;
    use fast_code_search::search::SearchEngine;
    use tempfile::TempDir;

    let temp = TempDir::new()?;
    let mut paths = Vec::new();
    for i in 0..5 {
        let p = temp.path().join(format!("file{}.rs", i));
        std::fs::write(&p, format!("fn unique_token_{i}() {{ let x = {i}; }}\n"))?;
        paths.push(p);
    }

    let index_path = temp.path().join("index.bin");
    let config = IndexerConfig {
        paths: vec![temp.path().to_string_lossy().to_string()],
        ..Default::default()
    };

    {
        age_files(temp.path());
        let mut eng = SearchEngine::new();
        for p in &paths {
            eng.index_file(p)?;
        }
        eng.save_index(&index_path, &config)?;
    }

    // Make file #1 stale (different size => detected as stale on reload).
    std::fs::write(&paths[1], "fn unique_token_1_modified_substantially() {}\n")?;

    let mut eng2 = SearchEngine::new();
    eng2.load_index_with_reconciliation(&index_path, &config)?;

    // Each unchanged file's unique token must resolve to its OWN file.
    for i in [0usize, 2, 3, 4] {
        let results = eng2.search(&format!("unique_token_{i}"), 10);
        assert!(
            results
                .iter()
                .any(|m| m.file_path.ends_with(&format!("file{}.rs", i))),
            "token {i} must map to file{i}.rs after reload; got {:?}",
            results.iter().map(|m| &m.file_path).collect::<Vec<_>>()
        );
    }

    Ok(())
}

/// Roadmap 1.8: directory rename and delete events (the watcher reports only
/// the directory path) must remove every file under the old path and index
/// every eligible file under the new one. Previously both were silent no-ops.
#[tokio::test]
async fn test_directory_rename_and_delete_update_index() -> Result<()> {
    use fast_code_search::config::IndexerConfig;
    use fast_code_search::search::{apply_change, FileChange, SearchEngine};
    use tempfile::TempDir;

    let temp = TempDir::new()?;
    let old_dir = temp.path().join("old_mod");
    std::fs::create_dir_all(old_dir.join("nested"))?;
    std::fs::write(old_dir.join("a.rs"), "fn dir_token_a() {}\n")?;
    std::fs::write(old_dir.join("b.rs"), "fn dir_token_b() {}\n")?;
    std::fs::write(old_dir.join("nested/c.rs"), "fn dir_token_c() {}\n")?;
    let other = temp.path().join("other.rs");
    std::fs::write(&other, "fn other_token() {}\n")?;

    let config = IndexerConfig {
        paths: vec![temp.path().to_string_lossy().to_string()],
        ..Default::default()
    };
    let mut eng = SearchEngine::new();
    for p in [
        old_dir.join("a.rs"),
        old_dir.join("b.rs"),
        old_dir.join("nested/c.rs"),
        other.clone(),
    ] {
        eng.index_file(&p)?;
    }
    assert_eq!(eng.search("dir_token_c", 10).len(), 1);

    // Rename the directory on disk, then apply the event the watcher emits.
    let new_dir = temp.path().join("new_mod");
    std::fs::rename(&old_dir, &new_dir)?;
    let outcome = apply_change(
        &mut eng,
        &FileChange::Renamed {
            from: old_dir.clone(),
            to: new_dir.clone(),
        },
        &config,
    );
    assert_eq!((outcome.removed, outcome.indexed), (3, 3), "{outcome:?}");

    for tok in ["dir_token_a", "dir_token_b", "dir_token_c"] {
        let hits = eng.search(tok, 10);
        assert_eq!(hits.len(), 1, "{tok}: {hits:?}");
        assert!(
            hits[0].file_path.contains("new_mod") && !hits[0].file_path.contains("old_mod"),
            "{tok} must resolve under the new directory: {}",
            hits[0].file_path
        );
    }
    assert_eq!(
        eng.search("other_token", 10).len(),
        1,
        "unrelated file untouched"
    );

    // Delete the directory; the watcher reports only the directory path.
    std::fs::remove_dir_all(&new_dir)?;
    let outcome = apply_change(&mut eng, &FileChange::Deleted(new_dir.clone()), &config);
    assert_eq!(outcome.removed, 3, "{outcome:?}");
    for tok in ["dir_token_a", "dir_token_b", "dir_token_c"] {
        assert!(eng.search(tok, 10).is_empty(), "{tok} must be gone");
    }
    assert_eq!(eng.search("other_token", 10).len(), 1);
    Ok(())
}

/// Roadmap 2.9: searches running concurrently with incremental updates must
/// never panic or observe a half-applied state (a file is either fully old
/// or fully new), and the final state must be correct.
#[tokio::test]
async fn test_concurrent_search_during_updates() -> Result<()> {
    use fast_code_search::search::SearchEngine;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tempfile::TempDir;

    let temp = TempDir::new()?;
    let mut files = Vec::new();
    for i in 0..20 {
        let p = temp.path().join(format!("c{i}.rs"));
        std::fs::write(&p, format!("fn conc_token_{i}_v0() {{}}\n"))?;
        files.push(p);
    }
    let engine = Arc::new(RwLock::new(SearchEngine::new()));
    {
        let mut e = engine.write().unwrap();
        for p in &files {
            e.index_file(p)?;
        }
        e.finalize();
    }

    use std::sync::atomic::AtomicUsize;
    let stop = Arc::new(AtomicBool::new(false));
    let searches = Arc::new(AtomicUsize::new(0));
    let searcher = {
        let engine = engine.clone();
        let stop = stop.clone();
        let searches = searches.clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                if let Ok(e) = engine.try_read() {
                    // Every version of every file has exactly one definition.
                    // A file being rewritten on disk (truncate + write, as
                    // editors do) may transiently read as empty, so 0 hits is
                    // tolerated; 2+ would mean a duplicate id or stale postings.
                    // Probe a rotating subset so each read-lock hold is short
                    // (a debug-build search costs milliseconds).
                    let n = searches.load(Ordering::Relaxed);
                    for i in (n % 4..20).step_by(4) {
                        let hits = e.search(&format!("conc_token_{i}_v"), 10);
                        assert!(hits.len() <= 1, "file {i} has {} live versions", hits.len());
                    }
                    searches.fetch_add(1, Ordering::Relaxed);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        })
    };

    // The point is overlap: searches between the writes of one round, with
    // some files at the new version and some at the old. The searcher only
    // gets in while no write lock is held, and the writer takes it again at
    // once, so how often it gets in depends on the scheduler (on a macOS
    // runner, sometimes fewer than 3 times in 40 rounds). So after each file
    // the writer waits, briefly, for one more search: the overlap is made,
    // not hoped for.
    let wait_for_search = |after: usize| {
        let start = std::time::Instant::now();
        // A searcher that panicked stops counting; leave the wait so the
        // join below reports its panic.
        while searches.load(Ordering::Relaxed) <= after && !searcher.is_finished() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "search thread never got the lock"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    wait_for_search(0);
    let searched_before = searches.load(Ordering::Relaxed);
    let rounds = 5;
    for round in 1..=rounds {
        for (i, p) in files.iter().enumerate() {
            std::fs::write(p, format!("fn conc_token_{i}_v{round}() {{}}\n"))?;
            engine.write().unwrap().update_file(p)?;
            if i % 7 == 3 {
                wait_for_search(searches.load(Ordering::Relaxed));
            }
        }
    }
    stop.store(true, Ordering::Relaxed);
    searcher.join().expect("search thread panicked");
    assert!(
        searches.load(Ordering::Relaxed) >= searched_before + 3,
        "searches did not overlap the updates"
    );

    let e = engine.read().unwrap();
    for i in 0..20 {
        let hits = e.search(&format!("conc_token_{i}_v{rounds}"), 10);
        assert_eq!(hits.len(), 1, "final content for {i}");
        assert!(e.search(&format!("conc_token_{i}_v0"), 10).is_empty());
    }
    assert_eq!(e.get_stats().num_files, 20, "no duplicate ids");
    Ok(())
}

/// Roadmap 2.9: the real `notify` watcher reports create, modify, delete and
/// rename as `FileChange`s (with a short debounce), and those changes applied
/// through `apply_changes` leave the index matching the disk.
#[tokio::test]
async fn test_real_watcher_events_end_to_end() -> Result<()> {
    use fast_code_search::config::IndexerConfig;
    use fast_code_search::search::{apply_changes, FileWatcher, SearchEngine, WatcherConfig};
    use tempfile::TempDir;

    let temp = TempDir::new()?;
    let root = temp.path().canonicalize()?;
    let config = IndexerConfig {
        paths: vec![root.to_string_lossy().to_string()],
        ..Default::default()
    };
    let mut engine = SearchEngine::new();
    let watcher = FileWatcher::new(WatcherConfig {
        paths: vec![root.clone()],
        exclude_patterns: Vec::new(),
        skip: Vec::new(),
    })?;

    // Backends differ in how many events one disk operation produces and
    // when they arrive: inotify is precise, FSEvents on macOS coalesces and
    // can deliver the halves of a rename late and unpaired, so the first
    // event seen after an operation may belong to the previous one. Each
    // step therefore keeps draining events (quiet gap 500 ms), applying them
    // and re-checking the expected end state until it holds or 8 s pass,
    // which is what any consumer of the watcher has to do anyway.
    fn settle(
        watcher: &FileWatcher,
        engine: &mut SearchEngine,
        config: &IndexerConfig,
        what: &str,
        ok: impl Fn(&SearchEngine) -> bool,
    ) {
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        let mut seen: Vec<String> = Vec::new();
        loop {
            let mut batch = Vec::new();
            while let Some(c) = watcher.recv_timeout(Duration::from_millis(500)) {
                batch.push(c);
            }
            seen.extend(batch.iter().map(|c| format!("{c:?}")));
            if !batch.is_empty() {
                apply_changes(engine, &batch, config);
            }
            if ok(engine) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{what}: expected state not reached; files={} events={seen:?}",
                engine.get_stats().num_files
            );
        }
    }

    // create
    let a = root.join("w_a.rs");
    std::fs::write(&a, "fn watch_created() {}\n")?;
    settle(&watcher, &mut engine, &config, "create", |e| {
        e.search("watch_created", 5).len() == 1
    });

    // modify
    std::fs::write(&a, "fn watch_modified() {}\n")?;
    settle(&watcher, &mut engine, &config, "modify", |e| {
        e.search("watch_created", 5).is_empty() && e.search("watch_modified", 5).len() == 1
    });

    // rename
    let b = root.join("w_b.rs");
    std::fs::rename(&a, &b)?;
    settle(&watcher, &mut engine, &config, "rename", |e| {
        let hits = e.search("watch_modified", 5);
        hits.len() == 1 && hits[0].file_path.ends_with("w_b.rs")
    });

    // delete
    std::fs::remove_file(&b)?;
    settle(&watcher, &mut engine, &config, "delete", |e| {
        e.search("watch_modified", 5).is_empty() && e.get_stats().num_files == 0
    });
    Ok(())
}

/// Roadmap 2.6: imports that were still unresolved at save time survive a
/// checkpoint restore, so a file indexed after the reload still gains its
/// incoming edge.
#[tokio::test]
async fn test_unresolved_imports_survive_reload() -> Result<()> {
    use fast_code_search::config::IndexerConfig;
    use fast_code_search::search::SearchEngine;
    use tempfile::TempDir;

    let temp = TempDir::new()?;
    let main_rs = temp.path().join("main.rs");
    let helper_rs = temp.path().join("helper.rs");
    std::fs::write(&main_rs, "mod helper;\nfn main() {}\n")?;
    let index_path = temp.path().join("index.bin");
    let config = IndexerConfig {
        paths: vec![temp.path().to_string_lossy().to_string()],
        ..Default::default()
    };
    {
        age_files(temp.path());
        let mut eng = SearchEngine::new();
        eng.index_file(&main_rs)?;
        eng.resolve_imports();
        assert_eq!(eng.waiting_imports_count(), 1);
        eng.save_index(&index_path, &config)?;
    }

    let mut eng2 = SearchEngine::new();
    eng2.load_index_with_reconciliation(&index_path, &config)?;
    assert_eq!(eng2.waiting_imports_count(), 1, "parked import restored");

    std::fs::write(&helper_rs, "pub fn help() {}\n")?;
    eng2.index_file(&helper_rs)?;
    eng2.resolve_imports_incremental();
    let helper_id = eng2.find_file_id(&helper_rs.to_string_lossy()).unwrap();
    let main_id = eng2.find_file_id(&main_rs.to_string_lossy()).unwrap();
    assert_eq!(eng2.get_dependents(helper_id), vec![main_id]);
    assert_eq!(eng2.waiting_imports_count(), 0);
    Ok(())
}

/// Roadmap 4.1: display paths (what results and the UI round-trip) resolve
/// through their root without a per-file scan, and unambiguously when two
/// roots contain the same relative path.
#[tokio::test]
async fn test_find_file_id_by_display_path_across_roots() -> Result<()> {
    use fast_code_search::search::SearchEngine;
    use tempfile::TempDir;

    let temp = TempDir::new()?;
    let root_a = temp.path().join("alpha");
    let root_b = temp.path().join("beta");
    for r in [&root_a, &root_b] {
        std::fs::create_dir_all(r.join("src"))?;
    }
    std::fs::write(root_a.join("src/main.rs"), "fn in_alpha() {}\n")?;
    std::fs::write(root_b.join("src/main.rs"), "fn in_beta() {}\n")?;

    let mut eng = SearchEngine::new();
    eng.add_root_path(&root_a);
    eng.add_root_path(&root_b);
    eng.index_file(root_a.join("src/main.rs"))?;
    eng.index_file(root_b.join("src/main.rs"))?;

    let a = eng
        .find_file_id("alpha/src/main.rs")
        .expect("alpha display path");
    let b = eng
        .find_file_id("beta/src/main.rs")
        .expect("beta display path");
    assert_ne!(a, b);
    assert_eq!(eng.get_file_path(a).as_deref(), Some("alpha/src/main.rs"));
    assert_eq!(eng.get_file_path(b).as_deref(), Some("beta/src/main.rs"));
    // Search results round-trip to the right file.
    let hit = &eng.search("in_beta", 5)[0];
    assert_eq!(eng.find_file_id(&hit.file_path), Some(b));
    // Unknown display path under a known root is not found (no suffix guess).
    assert_eq!(eng.find_file_id("beta/src/missing.rs"), None);
    Ok(())
}

/// Roadmap 2.3: watcher paths are matched by canonical path, never by suffix.
/// A non-canonical spelling of an indexed file must update it in place (no
/// duplicate id, no trigram accumulation), and a different file whose path
/// merely ends with the same suffix must not be mistaken for it.
#[tokio::test]
async fn test_update_file_uses_canonical_exact_match() -> Result<()> {
    use fast_code_search::search::SearchEngine;
    use tempfile::TempDir;

    let temp = TempDir::new()?;
    std::fs::create_dir_all(temp.path().join("sub"))?;
    let file = temp.path().join("sub/main.rs");
    std::fs::write(&file, "fn canon_v1() {}\n")?;
    let mut eng = SearchEngine::new();
    eng.index_file(&file)?;
    let files_before = eng.get_stats().num_files;

    // 50 updates through a non-canonical spelling of the same path.
    let dotted = temp.path().join("sub").join(".").join("main.rs");
    for i in 0..50 {
        std::fs::write(&file, format!("fn canon_v{i}_more() {{}}\n"))?;
        eng.update_file(&dotted)?;
    }
    assert_eq!(eng.get_stats().num_files, files_before, "no duplicate ids");
    assert!(eng.search("canon_v1() ", 10).is_empty(), "old content gone");
    assert_eq!(eng.search("canon_v49_more", 10).len(), 1);

    // A path that only shares a suffix is NOT this file.
    let other_dir = temp.path().join("elsewhere");
    std::fs::create_dir_all(&other_dir)?;
    let other = other_dir.join("main.rs");
    std::fs::write(&other, "fn other_main_token() {}\n")?;
    assert!(
        !eng.remove_file(&other),
        "an unindexed file with a matching suffix must not remove the indexed one"
    );
    assert_eq!(eng.search("canon_v49_more", 10).len(), 1);
    Ok(())
}

/// Roadmap 2.1: a burst of watcher events is coalesced per path and applied
/// as one batch: a rename followed by a modify of the new path indexes the
/// file once, deletes are removed in one pass, and a delete after a modify of
/// the same path wins.
#[tokio::test]
async fn test_apply_changes_batches_and_coalesces() -> Result<()> {
    use fast_code_search::config::IndexerConfig;
    use fast_code_search::search::{apply_changes, FileChange, SearchEngine};
    use tempfile::TempDir;

    let temp = TempDir::new()?;
    let mk = |name: &str, body: &str| -> Result<std::path::PathBuf> {
        let p = temp.path().join(name);
        std::fs::write(&p, body)?;
        Ok(p)
    };
    let a = mk("a.rs", "fn batch_a() {}\n")?;
    let b = mk("b.rs", "fn batch_b() {}\n")?;
    let c = mk("c.rs", "fn batch_c() {}\n")?;
    let d = mk("d.rs", "fn batch_d() {}\n")?;
    let config = IndexerConfig {
        paths: vec![temp.path().to_string_lossy().to_string()],
        ..Default::default()
    };
    let mut eng = SearchEngine::new();
    for p in [&a, &b, &c, &d] {
        eng.index_file(p)?;
    }
    eng.finalize();

    // Burst: delete a and b; rename c -> e then "modify" e; modify d then delete d.
    let e = temp.path().join("e.rs");
    std::fs::rename(&c, &e)?;
    std::fs::write(&e, "fn batch_e_new() {}\n")?;
    std::fs::remove_file(&a)?;
    std::fs::remove_file(&b)?;
    std::fs::remove_file(&d)?;
    let changes = vec![
        FileChange::Deleted(a.clone()),
        FileChange::Modified(d.clone()),
        FileChange::Renamed {
            from: c.clone(),
            to: e.clone(),
        },
        FileChange::Modified(e.clone()),
        FileChange::Deleted(b.clone()),
        FileChange::Deleted(d.clone()),
    ];
    let outcome = apply_changes(&mut eng, &changes, &config);
    assert_eq!(outcome.removed, 4, "{outcome:?}"); // a, b, c(old), d
    assert_eq!(outcome.indexed, 1, "{outcome:?}"); // e, once

    for gone in ["batch_a", "batch_b", "batch_c", "batch_d"] {
        assert!(eng.search(gone, 10).is_empty(), "{gone} must be gone");
    }
    let hits = eng.search("batch_e_new", 10);
    assert_eq!(hits.len(), 1);
    assert!(hits[0].file_path.ends_with("e.rs"));
    Ok(())
}

/// Roadmap 1.8 / 2.4: the watcher applies the same eligibility rules as the
/// initial build. A changed file with a non-included extension is not indexed
/// and an excluded path is dropped.
#[tokio::test]
async fn test_watcher_change_respects_eligibility() -> Result<()> {
    use fast_code_search::config::IndexerConfig;
    use fast_code_search::search::{apply_change, FileChange, SearchEngine};
    use tempfile::TempDir;

    let temp = TempDir::new()?;
    let log = temp.path().join("run.log");
    std::fs::write(&log, "log_only_token\n")?;
    let rs = temp.path().join("keep.rs");
    std::fs::write(&rs, "fn keep_token() {}\n")?;

    let config = IndexerConfig {
        paths: vec![temp.path().to_string_lossy().to_string()],
        include_extensions: vec!["rs".to_string()],
        ..Default::default()
    };
    let mut eng = SearchEngine::new();
    let o = apply_change(&mut eng, &FileChange::Modified(log.clone()), &config);
    assert!(
        !o.changed(),
        "non-included extension must not be indexed: {o:?}"
    );
    assert!(eng.search("log_only_token", 10).is_empty());
    let o = apply_change(&mut eng, &FileChange::Modified(rs.clone()), &config);
    assert_eq!(o.indexed, 1);
    assert_eq!(eng.search("keep_token", 10).len(), 1);
    Ok(())
}

/// Roadmap 1.4: the persisted mtime/size must describe the content that was
/// indexed, not the on-disk state at save time. A file edited between indexing
/// and saving must be reported stale on reload (previously the fresh stat was
/// persisted alongside the old trigrams and the edit was never detected).
#[tokio::test]
async fn test_edit_between_index_and_save_is_detected_as_stale() -> Result<()> {
    use fast_code_search::config::IndexerConfig;
    use fast_code_search::search::SearchEngine;
    use tempfile::TempDir;

    let temp = TempDir::new()?;
    let file = temp.path().join("edited.rs");
    std::fs::write(&file, "fn before_token() {}\n")?;
    let index_path = temp.path().join("index.bin");
    let config = IndexerConfig {
        paths: vec![temp.path().to_string_lossy().to_string()],
        ..Default::default()
    };

    {
        let mut eng = SearchEngine::new();
        eng.index_file(&file)?;
        // Edit AFTER indexing, BEFORE saving (different size so the check does
        // not depend on second-granularity mtimes).
        std::fs::write(&file, "fn after_token_with_longer_name() {}\n")?;
        eng.save_index(&index_path, &config)?;
    }

    let mut eng2 = SearchEngine::new();
    let result = eng2.load_index_with_reconciliation(&index_path, &config)?;
    assert!(
        result.stale_files.iter().any(|p| p.ends_with("edited.rs")),
        "edited file must be reported stale; got stale={:?}",
        result.stale_files
    );
    Ok(())
}

/// Roadmap 1.1 (P0): saving after `remove_file` must persist a consistent
/// index. The file table is compacted over tombstones, so trigram bitmaps,
/// symbols and dependency edges must be remapped onto positions; otherwise
/// every file after the removed one is misattributed (or lost) on reload.
#[tokio::test]
async fn test_save_after_remove_keeps_ids_consistent() -> Result<()> {
    use fast_code_search::config::IndexerConfig;
    use fast_code_search::search::SearchEngine;
    use tempfile::TempDir;

    let temp = TempDir::new()?;
    let mut paths = Vec::new();
    for i in 0..4 {
        let p = temp.path().join(format!("file{}.rs", i));
        std::fs::write(&p, format!("fn unique_token_{i}() {{ let x = {i}; }}\n"))?;
        paths.push(p);
    }
    let index_path = temp.path().join("index.bin");
    let config = IndexerConfig {
        paths: vec![temp.path().to_string_lossy().to_string()],
        ..Default::default()
    };

    {
        age_files(temp.path());
        let mut eng = SearchEngine::new();
        for p in &paths {
            eng.index_file(p)?;
        }
        // Remove the middle file (id 1) the way the watcher does, then save.
        assert!(eng.remove_file(&paths[1]));
        std::fs::remove_file(&paths[1])?;
        eng.save_index(&index_path, &config)?;
    }

    let mut eng2 = SearchEngine::new();
    eng2.load_index_with_reconciliation(&index_path, &config)?;

    for i in [0usize, 2, 3] {
        let results = eng2.search(&format!("unique_token_{i}"), 10);
        let got: Vec<&str> = results.iter().map(|m| m.file_path.as_str()).collect();
        assert_eq!(
            got.len(),
            1,
            "token {i} must hit exactly one file after reload; got {got:?}"
        );
        assert!(
            got[0].ends_with(&format!("file{i}.rs")),
            "token {i} must map to file{i}.rs after reload; got {got:?}"
        );
        // Symbols were persisted in the same compacted order.
        let syms = eng2.search_symbols(&format!("unique_token_{i}"), "", "", 10)?;
        assert!(
            syms.iter()
                .any(|m| m.file_path.ends_with(&format!("file{i}.rs"))),
            "symbol unique_token_{i} must resolve to file{i}.rs; got {:?}",
            syms.iter().map(|m| &m.file_path).collect::<Vec<_>>()
        );
    }
    // The removed file must not come back.
    assert!(eng2.search("unique_token_1", 10).is_empty());

    Ok(())
}

/// 2.2: Modifying, deleting, and renaming files updates the index so searches
/// reflect only the current on-disk content.
#[tokio::test]
async fn test_incremental_update_remove_rename() -> Result<()> {
    use fast_code_search::search::SearchEngine;
    use tempfile::TempDir;

    // Replace a file's content via write-temp-then-rename, mimicking how editors
    // (and the watcher's intended flow) modify files. A plain in-place truncate
    // fails on Windows while the engine holds a memory map on the file.
    fn atomic_write(path: &std::path::Path, content: &str) -> Result<()> {
        let tmp = path.with_extension("tmp_write");
        std::fs::write(&tmp, content)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    let temp = TempDir::new()?;
    let a = temp.path().join("a.rs");
    let b = temp.path().join("b.rs");
    std::fs::write(&a, "fn alpha_token() {}\n")?;
    std::fs::write(&b, "fn beta_token() {}\n")?;

    let mut eng = SearchEngine::new();
    eng.index_file(&a)?;
    eng.index_file(&b)?;

    assert!(!eng.search("alpha_token", 10).is_empty());
    assert!(!eng.search("beta_token", 10).is_empty());

    // Modify a.rs: replace its content entirely.
    atomic_write(&a, "fn gamma_token() {}\n")?;
    eng.update_file(&a)?;
    assert!(
        eng.search("alpha_token", 10).is_empty(),
        "old content must be gone after update"
    );
    assert!(
        !eng.search("gamma_token", 10).is_empty(),
        "new content must be searchable after update"
    );

    // Delete b.rs.
    assert!(
        eng.remove_file(&b),
        "remove_file should find and remove b.rs"
    );
    assert!(
        eng.search("beta_token", 10).is_empty(),
        "deleted file must not match"
    );

    // Rename a.rs -> c.rs (delete old path, index new).
    let c = temp.path().join("c.rs");
    std::fs::rename(&a, &c)?;
    eng.remove_file(&a);
    eng.update_file(&c)?;
    let res = eng.search("gamma_token", 10);
    assert!(
        res.iter().any(|m| m.file_path.ends_with("c.rs")),
        "renamed file must be searchable under its new path; got {:?}",
        res.iter().map(|m| &m.file_path).collect::<Vec<_>>()
    );
    assert!(
        !res.iter().any(|m| m.file_path.ends_with("a.rs")),
        "old path must no longer appear"
    );

    Ok(())
}

/// 3.1: regex alternation must return complete results — a file that contains
/// only one branch of `hello|world` must still be found (regression: the old
/// single-best-literal pre-filter dropped it).
#[tokio::test]
async fn test_regex_alternation_returns_all_branches() -> Result<()> {
    use fast_code_search::search::SearchEngine;
    use tempfile::TempDir;

    let temp = TempDir::new()?;
    let only_hello = temp.path().join("h.rs");
    let only_world = temp.path().join("w.rs");
    std::fs::write(&only_hello, "fn hello_here() {}\n")?;
    std::fs::write(&only_world, "fn world_here() {}\n")?;

    let mut eng = SearchEngine::new();
    eng.index_file(&only_hello)?;
    eng.index_file(&only_world)?;

    let results = eng.search_regex("hello|world", "", "", 50)?;
    assert!(
        results.iter().any(|m| m.file_path.ends_with("h.rs")),
        "must find the file containing only 'hello'"
    );
    assert!(
        results.iter().any(|m| m.file_path.ends_with("w.rs")),
        "must find the file containing only 'world' (regression)"
    );

    Ok(())
}

/// Roadmap 4.x: `server.cors_origins` controls the `Access-Control-Allow-Origin`
/// header. Empty (the default) means no CORS headers at all; a listed origin is
/// echoed back only for that origin; `"*"` allows any origin.
#[tokio::test]
async fn test_cors_headers_follow_configuration() -> Result<()> {
    use fast_code_search::web::{create_router_with_options, RouterOptions};

    async fn serve(cors_origins: Vec<String>) -> Result<std::net::SocketAddr> {
        let engine: AppState = Arc::new(RwLock::new(SearchEngine::new()));
        let progress = Arc::new(RwLock::new(IndexingProgress::default()));
        let progress_tx = create_progress_broadcaster();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let opts = RouterOptions {
            cors_origins,
            ..Default::default()
        };
        let router = create_router_with_options(engine, progress, progress_tx, None, &opts);
        tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("HTTP server failed");
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        Ok(addr)
    }
    let client = reqwest::Client::new();
    let allow_origin = |resp: &reqwest::Response| {
        resp.headers()
            .get("access-control-allow-origin")
            .map(|v| v.to_str().unwrap().to_string())
    };

    // Default: same-origin only, no CORS header even with an Origin.
    let addr = serve(Vec::new()).await?;
    let resp = client
        .get(format!("http://{addr}/api/health"))
        .header("Origin", "https://app.example")
        .send()
        .await?;
    assert_eq!(resp.status(), 200);
    assert_eq!(allow_origin(&resp), None, "no CORS layer by default");

    // A listed origin is echoed; an unlisted one gets nothing; preflight works.
    let addr = serve(vec!["https://app.example".to_string()]).await?;
    let resp = client
        .get(format!("http://{addr}/api/health"))
        .header("Origin", "https://app.example")
        .send()
        .await?;
    assert_eq!(allow_origin(&resp).as_deref(), Some("https://app.example"));
    let resp = client
        .get(format!("http://{addr}/api/health"))
        .header("Origin", "https://evil.example")
        .send()
        .await?;
    assert_eq!(
        allow_origin(&resp),
        None,
        "unlisted origin must not be allowed"
    );
    let resp = client
        .request(
            reqwest::Method::OPTIONS,
            format!("http://{addr}/api/search"),
        )
        .header("Origin", "https://app.example")
        .header("Access-Control-Request-Method", "GET")
        .send()
        .await?;
    assert_eq!(resp.status(), 200, "preflight");
    assert_eq!(allow_origin(&resp).as_deref(), Some("https://app.example"));

    // Wildcard.
    let addr = serve(vec!["*".to_string()]).await?;
    let resp = client
        .get(format!("http://{addr}/api/health"))
        .header("Origin", "https://anywhere.example")
        .send()
        .await?;
    assert_eq!(allow_origin(&resp).as_deref(), Some("*"));
    Ok(())
}

/// `/ws/progress` completes the WebSocket handshake and immediately pushes the
/// current status as a JSON text frame, then relays broadcast progress updates.
#[tokio::test]
async fn test_ws_progress_handshake_and_updates() -> Result<()> {
    use fast_code_search::web::{create_router_with_options, RouterOptions};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let engine: AppState = Arc::new(RwLock::new(SearchEngine::new()));
    let progress = Arc::new(RwLock::new(IndexingProgress::default()));
    let progress_tx = create_progress_broadcaster();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let router = create_router_with_options(
        engine,
        progress.clone(),
        progress_tx.clone(),
        None,
        &RouterOptions::default(),
    );
    tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("HTTP server failed");
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Raw handshake: no websocket client dependency needed.
    let mut stream = tokio::net::TcpStream::connect(addr).await?;
    stream
        .write_all(
            format!(
                "GET /ws/progress HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\n\
                 Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                 Sec-WebSocket-Version: 13\r\n\r\n"
            )
            .as_bytes(),
        )
        .await?;

    // Read until the end of the HTTP response headers.
    let mut buf = Vec::new();
    let header_end = loop {
        let mut chunk = [0u8; 1024];
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk)).await??;
        assert!(n > 0, "connection closed during handshake");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    assert!(
        head.to_ascii_lowercase().contains("sec-websocket-accept:"),
        "{head}"
    );
    buf.drain(..header_end);

    // Minimal server-to-client frame reader (unmasked, FIN, text).
    async fn read_text_frame(
        stream: &mut tokio::net::TcpStream,
        buf: &mut Vec<u8>,
    ) -> Result<String> {
        loop {
            if buf.len() >= 2 {
                let opcode = buf[0] & 0x0f;
                let mut len = (buf[1] & 0x7f) as usize;
                let mut hdr = 2;
                if len == 126 && buf.len() >= 4 {
                    len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
                    hdr = 4;
                } else if len == 127 && buf.len() >= 10 {
                    len = u64::from_be_bytes(buf[2..10].try_into().unwrap()) as usize;
                    hdr = 10;
                }
                if (len < 126 || hdr > 2) && buf.len() >= hdr + len {
                    let payload = buf[hdr..hdr + len].to_vec();
                    buf.drain(..hdr + len);
                    assert_eq!(opcode, 0x1, "expected a text frame");
                    return Ok(String::from_utf8(payload)?);
                }
            }
            let mut chunk = [0u8; 4096];
            let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk)).await??;
            anyhow::ensure!(n > 0, "connection closed before a frame arrived");
            buf.extend_from_slice(&chunk[..n]);
        }
    }

    // Initial status pushed on connect.
    let first: serde_json::Value =
        serde_json::from_str(&read_text_frame(&mut stream, &mut buf).await?)?;
    assert!(first.is_object(), "{first}");

    // A broadcast progress update is relayed.
    {
        let mut p = progress.write().unwrap();
        p.files_discovered = 4242;
        p.message = "ws relay probe".to_string();
        let _ = progress_tx.send(p.clone());
    }
    let second = read_text_frame(&mut stream, &mut buf).await?;
    assert!(
        second.contains("ws relay probe") || second.contains("4242"),
        "{second}"
    );
    Ok(())
}

/// `/api/search?references=true` returns call sites of the identifier with
/// `match_type = SYMBOL_REFERENCE`, and `symbols=true` still returns only the
/// definition.
#[tokio::test]
async fn test_http_search_references() -> Result<()> {
    use fast_code_search::web::{create_router_with_options, RouterOptions};

    let temp = TempDir::new()?;
    std::fs::write(
        temp.path().join("r.rs"),
        "fn target() {}\nfn caller() {\n    target();\n}\n",
    )?;
    let engine: AppState = Arc::new(RwLock::new(SearchEngine::new()));
    {
        let mut e = engine.write().unwrap();
        e.add_root_path(temp.path());
        e.index_file(temp.path().join("r.rs"))?;
        e.finalize();
    }
    let progress = Arc::new(RwLock::new(IndexingProgress::default()));
    let progress_tx = create_progress_broadcaster();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let router = create_router_with_options(
        engine,
        progress,
        progress_tx,
        None,
        &RouterOptions::default(),
    );
    tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("HTTP server failed");
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let client = reqwest::Client::new();
    let body: serde_json::Value = client
        .get(format!("http://{addr}/api/search"))
        .query(&[("q", "target"), ("references", "true")])
        .send()
        .await?
        .json()
        .await?;
    let results = body["results"].as_array().unwrap();
    assert_eq!(results.len(), 1, "{body}");
    assert_eq!(results[0]["match_type"], "SYMBOL_REFERENCE");
    assert_eq!(results[0]["line_number"], 3);
    assert_eq!(results[0]["match_column"], 4);

    let body: serde_json::Value = client
        .get(format!("http://{addr}/api/search"))
        .query(&[("q", "target"), ("symbols", "true")])
        .send()
        .await?
        .json()
        .await?;
    let results = body["results"].as_array().unwrap();
    assert_eq!(results.len(), 1, "{body}");
    assert_eq!(results[0]["match_type"], "SYMBOL_DEFINITION");
    assert_eq!(results[0]["line_number"], 1);
    Ok(())
}

/// A watcher backend can drop the rename-away / delete half of an operation
/// (FSEvents on macOS does). Applying only the surviving event must still
/// drop the entry whose file is gone, instead of leaving a zombie that
/// search can never retrieve.
#[tokio::test]
async fn test_lost_delete_event_is_healed_by_sibling_check() -> Result<()> {
    use fast_code_search::config::IndexerConfig;
    use fast_code_search::search::{apply_change, apply_changes, FileChange, SearchEngine};
    use tempfile::TempDir;

    let temp = TempDir::new()?;
    let root = temp.path().canonicalize()?;
    let config = IndexerConfig {
        paths: vec![root.to_string_lossy().to_string()],
        ..Default::default()
    };
    let a = root.join("zombie_a.rs");
    let keep = root.join("keep.rs");
    std::fs::write(&a, "fn zombie_token() {}\n")?;
    std::fs::write(&keep, "fn keep_token() {}\n")?;
    let mut engine = SearchEngine::new();
    engine.index_file(&a)?;
    engine.index_file(&keep)?;
    engine.finalize();
    assert_eq!(engine.get_stats().num_files, 2);

    // Rename on disk, but deliver only the destination half.
    let b = root.join("zombie_b.rs");
    std::fs::rename(&a, &b)?;
    let out = apply_changes(&mut engine, &[FileChange::Modified(b.clone())], &config);
    assert_eq!(out.indexed, 1);
    assert_eq!(out.removed, 1, "the vanished old name must be pruned");
    assert_eq!(engine.get_stats().num_files, 2);
    let hits = engine.search("zombie_token", 5);
    assert_eq!(hits.len(), 1);
    assert!(hits[0].file_path.ends_with("zombie_b.rs"));

    // Delete on disk with no event at all for it; any later event in the
    // same directory heals the index.
    std::fs::remove_file(&b)?;
    std::fs::write(&keep, "fn keep_token_v2() {}\n")?;
    let out = apply_change(&mut engine, &FileChange::Modified(keep.clone()), &config);
    assert_eq!(out.removed, 1);
    assert_eq!(engine.get_stats().num_files, 1);
    assert!(engine.search("zombie_token", 5).is_empty());
    assert_eq!(engine.search("keep_token_v2", 5).len(), 1);
    Ok(())
}

// =============================================================================
// Request bounds: offset, timeouts, gRPC guards
// =============================================================================

#[tokio::test]
async fn test_http_search_rejects_deep_offset() -> Result<()> {
    let ctx = setup_test_server().await?;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{}/api/search", ctx.http_url))
        .query(&[("q", "find_me_in_search"), ("offset", "100001")])
        .send()
        .await?;
    assert_eq!(resp.status(), 400);
    let body: serde_json::Value = resp.json().await?;
    assert!(
        body["error"].as_str().unwrap_or("").contains("offset"),
        "expected an offset error, got {body}"
    );

    // The boundary itself is accepted, and so is paging past 10000 (bug
    // report: the old limit).
    for offset in ["100000", "10001"] {
        let resp = client
            .get(format!("{}/api/search", ctx.http_url))
            .query(&[("q", "find_me_in_search"), ("offset", offset)])
            .send()
            .await?;
        assert_eq!(resp.status(), 200, "offset {offset}");
    }
    Ok(())
}

#[tokio::test]
async fn test_grpc_index_rejects_empty_paths() -> Result<()> {
    let ctx = setup_test_server().await?;
    let mut client = CodeSearchClient::connect(ctx.grpc_url).await?;

    let err = client
        .index(IndexRequest { paths: vec![] })
        .await
        .expect_err("empty paths must be rejected");
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    Ok(())
}

#[tokio::test]
async fn test_grpc_search_rejects_deep_offset() -> Result<()> {
    let ctx = setup_test_server().await?;
    let mut client = CodeSearchClient::connect(ctx.grpc_url).await?;

    let err = client
        .search(SearchRequest {
            query: "find_me_in_search".to_string(),
            max_results: 10,
            offset: 100_001,
            ..Default::default()
        })
        .await
        .expect_err("deep offsets must be rejected");
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    Ok(())
}

#[tokio::test]
async fn test_http_rejects_conflicting_modes_and_reports_display_paths() -> Result<()> {
    let ctx = setup_test_server().await?;
    let client = reqwest::Client::new();

    for (a, b) in [("regex", "true"), ("symbols", "true")] {
        let resp = client
            .get(format!("{}/api/search", ctx.http_url))
            .query(&[("q", "find_me_in_search"), ("references", "true"), (a, b)])
            .send()
            .await?;
        assert_eq!(resp.status(), 400, "references + {a}");
    }

    // The regex error is reported once, not with a doubled prefix.
    let resp = client
        .get(format!("{}/api/search", ctx.http_url))
        .query(&[("q", "[unclosed"), ("regex", "true")])
        .send()
        .await?;
    assert_eq!(resp.status(), 400);
    let body: serde_json::Value = resp.json().await?;
    let msg = body["error"].as_str().unwrap_or("");
    assert_eq!(msg.matches("Invalid regex pattern").count(), 1, "{msg}");
    // ...and carries the parser's explanation, not just the pattern.
    assert!(msg.contains("unclosed character class"), "{msg}");

    // /api/context reports the same display path as search results.
    let resp = client
        .get(format!("{}/api/search", ctx.http_url))
        .query(&[("q", "find_me_in_search")])
        .send()
        .await?;
    let body: serde_json::Value = resp.json().await?;
    let file = body["results"][0]["file_path"]
        .as_str()
        .unwrap()
        .to_string();
    let resp = client
        .get(format!("{}/api/context", ctx.http_url))
        .query(&[("file", file.as_str()), ("line", "1"), ("context", "1")])
        .send()
        .await?;
    assert_eq!(resp.status(), 200);
    let ctx_body: serde_json::Value = resp.json().await?;
    assert_eq!(ctx_body["file"].as_str(), Some(file.as_str()));

    // Security headers on API and UI responses; the UI shell revalidates.
    for path in ["/api/search?q=x", "/", "/keyword.js"] {
        let resp = client
            .get(format!("{}{}", ctx.http_url, path))
            .send()
            .await?;
        assert_eq!(
            resp.headers()
                .get("x-content-type-options")
                .map(|v| v.to_str().unwrap()),
            Some("nosniff"),
            "{path}"
        );
        assert_eq!(
            resp.headers()
                .get("x-frame-options")
                .map(|v| v.to_str().unwrap()),
            Some("DENY"),
            "{path}"
        );
    }
    let resp = client
        .get(format!("{}/keyword.js", ctx.http_url))
        .send()
        .await?;
    assert_eq!(
        resp.headers()
            .get("cache-control")
            .map(|v| v.to_str().unwrap()),
        Some("no-cache")
    );
    Ok(())
}

/// Linux watches one directory at a time so excluded trees get no inotify
/// handle at all: nothing under node_modules produces an event, a new
/// directory is reported (so the main loop can watch it), and after
/// `ensure_watched` files created inside it are seen.
#[cfg(target_os = "linux")]
#[test]
fn test_watcher_skips_excluded_directories_and_follows_new_ones() -> Result<()> {
    use fast_code_search::search::{FileChange, FileWatcher, WatcherConfig};

    let temp = TempDir::new()?;
    let root = temp.path().canonicalize()?;
    std::fs::create_dir_all(root.join("src"))?;
    std::fs::create_dir_all(root.join("node_modules/pkg"))?;
    let mut watcher = FileWatcher::new(WatcherConfig {
        paths: vec![root.clone()],
        exclude_patterns: vec!["**/node_modules/**".to_string()],
        skip: Vec::new(),
    })?;
    std::thread::sleep(Duration::from_millis(200));

    let wait_for = |watcher: &FileWatcher, pred: &dyn Fn(&FileChange) -> bool| -> Vec<FileChange> {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut seen = Vec::new();
        while std::time::Instant::now() < deadline {
            if let Some(c) = watcher.recv_timeout(Duration::from_millis(200)) {
                let hit = pred(&c);
                seen.push(c);
                if hit {
                    return seen;
                }
            }
        }
        seen
    };
    let touches = |c: &FileChange, name: &str| match c {
        FileChange::Modified(p) | FileChange::Deleted(p) => p.ends_with(name),
        FileChange::Renamed { from, to } => from.ends_with(name) || to.ends_with(name),
    };

    // Excluded tree: no event at all.
    std::fs::write(root.join("node_modules/pkg/index.js"), "x")?;
    std::thread::sleep(Duration::from_millis(600));
    assert!(
        watcher.try_recv().is_none(),
        "excluded directory produced an event"
    );

    // Watched tree: the file is reported.
    std::fs::write(root.join("src/a.rs"), "fn a() {}")?;
    let seen = wait_for(&watcher, &|c| touches(c, "a.rs"));
    assert!(seen.iter().any(|c| touches(c, "a.rs")), "{seen:?}");

    // A new directory is reported so the consumer can watch it ...
    std::fs::create_dir_all(root.join("src/new"))?;
    let seen = wait_for(&watcher, &|c| touches(c, "new"));
    assert!(seen.iter().any(|c| touches(c, "new")), "{seen:?}");
    watcher.ensure_watched(&root.join("src/new"));

    // ... after which files created inside it are seen.
    std::fs::write(root.join("src/new/b.rs"), "fn b() {}")?;
    let seen = wait_for(&watcher, &|c| touches(c, "b.rs"));
    assert!(seen.iter().any(|c| touches(c, "b.rs")), "{seen:?}");
    Ok(())
}

// =============================================================================
// Import graph (/api/graph/*)
// =============================================================================

/// A small Python package: api -> service <-> util (a cycle), and tests
/// importing api and util.
/// A path typed into search finds the file: `files=N` adds path matches,
/// apart from the (unchanged) content results; MCP lists them first.
#[tokio::test]
async fn test_search_finds_files_by_path() -> Result<()> {
    let (base, _dir) = setup_graph_server().await?;
    let get = |q: &'static str| {
        let base = base.clone();
        async move {
            reqwest::Client::new()
                .get(format!("{base}/api/search"))
                .query(&[("q", q), ("files", "10")])
                .send()
                .await?
                .json::<serde_json::Value>()
                .await
        }
    };

    let search = get("pkg/api.py").await?;
    assert_eq!(search["total_files"], 1, "{search}");
    let file = &search["files"][0];
    let path = file["file_path"].as_str().unwrap();
    assert!(path.ends_with("pkg/api.py"), "{search}");
    let range = file["match_ranges"][0].as_array().unwrap();
    assert_eq!(
        &path[range[0].as_u64().unwrap() as usize..range[1].as_u64().unwrap() as usize],
        "pkg/api.py"
    );
    // No line mentions the path, so content results stay empty.
    assert_eq!(search["results"].as_array().unwrap().len(), 0, "{search}");

    // File names rank above directories; both `test_api.py` and `api.py`.
    let search = get("api").await?;
    let paths: Vec<&str> = search["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["file_path"].as_str().unwrap())
        .collect();
    assert_eq!(paths.len(), 2, "{search}");
    assert!(paths[0].ends_with("pkg/api.py"), "{paths:?}");
    assert!(paths[1].ends_with("tests/test_api.py"), "{paths:?}");

    // Not asked for: no `files` key, so existing clients see no change.
    let plain: serde_json::Value = reqwest::get(format!("{base}/api/search?q=api"))
        .await?
        .json()
        .await?;
    assert!(plain.get("files").is_none(), "{plain}");
    assert!(plain.get("total_files").is_none(), "{plain}");

    let (err, text) = mcp_tool(
        &base,
        "search_code",
        serde_json::json!({"query": "pkg/util.py"}),
    )
    .await?;
    assert!(!err, "{text}");
    assert!(text.starts_with("Files whose path matches (1):"), "{text}");
    assert!(text.contains("No content matches"), "{text}");
    Ok(())
}

async fn setup_graph_server() -> Result<(String, TempDir)> {
    let temp_dir = TempDir::new()?;
    let files = [
        ("pkg/__init__.py", ""),
        ("pkg/util.py", "import pkg.service\n"),
        ("pkg/service.py", "import os\nimport pkg.util\n"),
        (
            "pkg/api.py",
            "import pkg.service\nfrom .missing import thing\n",
        ),
        ("tests/test_api.py", "import pytest\nimport pkg.api\n"),
        ("tests/test_util.py", "import pkg.util\n"),
    ];
    let engine: AppState = Arc::new(RwLock::new(SearchEngine::new()));
    {
        let mut eng = engine.write().unwrap();
        for (rel, content) in files {
            let path = temp_dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(&path, content)?;
            eng.index_file(path)?;
        }
        eng.resolve_imports();
    }
    let progress = Arc::new(RwLock::new(IndexingProgress::default()));
    let router = create_router(engine, progress, create_progress_broadcaster(), None);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("HTTP server failed");
    });
    Ok((format!("http://{}", addr), temp_dir))
}

async fn get_graph(
    base: &str,
    endpoint: &str,
    query: &[(&str, &str)],
) -> Result<serde_json::Value> {
    let response = reqwest::Client::new()
        .get(format!("{base}/api/graph/{endpoint}"))
        .query(query)
        .send()
        .await?;
    assert!(
        response.status().is_success(),
        "{endpoint}: {}",
        response.status()
    );
    Ok(response.json().await?)
}

fn node_depths(body: &serde_json::Value) -> Vec<(String, i64)> {
    let mut out: Vec<(String, i64)> = body["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| {
            let path = n["path"].as_str().unwrap();
            // Paths are absolute here (no indexed root registered).
            let start = path.rfind("/pkg/").or(path.rfind("/tests/")).unwrap();
            let short = &path[start + 1..];
            (short.to_string(), n["depth"].as_i64().unwrap())
        })
        .collect();
    out.sort();
    out
}

#[tokio::test]
async fn test_graph_neighborhood_places_imports_left_and_importers_right() -> Result<()> {
    let (base, _dir) = setup_graph_server().await?;
    let body = get_graph(
        &base,
        "neighborhood",
        &[("file", "pkg/service.py"), ("depth", "2")],
    )
    .await?;
    assert_eq!(
        node_depths(&body),
        vec![
            ("pkg/api.py".to_string(), 1),
            ("pkg/service.py".to_string(), 0),
            ("pkg/util.py".to_string(), -1),
            ("tests/test_api.py".to_string(), 2),
            ("tests/test_util.py".to_string(), 2),
        ]
    );
    let util = body["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["path"].as_str().unwrap().ends_with("pkg/util.py"))
        .unwrap();
    assert_eq!(util["cycle"], true);
    assert!(body["edges"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["cycle"] == true));

    // A limit of one folds the rest of a level into `hidden`.
    let body = get_graph(
        &base,
        "neighborhood",
        &[("file", "pkg/service.py"), ("depth", "2"), ("limit", "1")],
    )
    .await?;
    assert_eq!(body["hidden"][0]["depth"], 2);
    assert_eq!(body["hidden"][0]["count"], 1);
    assert!(body["hidden"][0]["folder"]
        .as_str()
        .unwrap()
        .ends_with("tests"));
    Ok(())
}

#[tokio::test]
async fn test_graph_impact_lists_affected_tests() -> Result<()> {
    let (base, _dir) = setup_graph_server().await?;
    let body = get_graph(&base, "impact", &[("file", "pkg/util.py")]).await?;
    assert_eq!(body["affected"], 4, "service, api and both tests: {body}");
    assert_eq!(body["tests_total"], 2);
    // Nearest first: test_util imports util directly.
    assert!(body["tests"][0]
        .as_str()
        .unwrap()
        .ends_with("tests/test_util.py"));
    Ok(())
}

/// `/api/graph/change-impact`: several files at once, flat, tests apart,
/// with totals that name what the limit left out (MCP `change_impact`).
#[tokio::test]
async fn test_graph_change_impact_takes_several_files() -> Result<()> {
    let (base, _dir) = setup_graph_server().await?;
    let body = get_graph(
        &base,
        "change-impact",
        &[("files", "pkg/api.py;pkg/service.py")],
    )
    .await?;
    // util imports service, so it is affected too; api and service are not
    // counted as their own importers.
    assert_eq!(body["files"].as_array().unwrap().len(), 2, "{body}");
    assert_eq!(body["affected"], 3, "util and both tests: {body}");
    assert_eq!(body["tests_total"], 2, "{body}");
    assert_eq!(body["code_total"], 1, "{body}");
    assert_eq!(body["code"][0]["hops"], 1, "{body}");
    // Nearest distance from either file: test_api imports api directly.
    assert_eq!(body["tests"][0]["hops"], 1, "{body}");
    assert_eq!(body["limit"], 50, "the [mcp] default: {body}");

    let body = get_graph(
        &base,
        "change-impact",
        &[("files", "pkg/util.py"), ("limit", "1")],
    )
    .await?;
    assert_eq!(body["tests"].as_array().unwrap().len(), 1, "{body}");
    assert_eq!(
        body["tests_total"], 2,
        "the total still counts both: {body}"
    );
    assert!(body["tests"][0]["path"]
        .as_str()
        .unwrap()
        .ends_with("tests/test_util.py"));

    let response = reqwest::Client::new()
        .get(format!("{base}/api/graph/change-impact"))
        .query(&[("files", "pkg/nothing.py")])
        .send()
        .await?;
    assert_eq!(response.status(), 404);
    let response = reqwest::Client::new()
        .get(format!("{base}/api/graph/change-impact"))
        .query(&[("files", " ; ")])
        .send()
        .await?;
    assert_eq!(response.status(), 400);
    Ok(())
}

#[tokio::test]
async fn test_graph_path_and_imports() -> Result<()> {
    let (base, _dir) = setup_graph_server().await?;
    let body = get_graph(
        &base,
        "path",
        &[("from", "tests/test_api.py"), ("to", "pkg/util.py")],
    )
    .await?;
    assert_eq!(body["found"], true);
    assert_eq!(body["reversed"], false);
    assert_eq!(body["files"].as_array().unwrap().len(), 4);

    // Asked the other way round, the chain is found reversed.
    let body = get_graph(
        &base,
        "path",
        &[("from", "pkg/util.py"), ("to", "tests/test_api.py")],
    )
    .await?;
    assert_eq!(body["reversed"], true);

    let body = get_graph(&base, "imports", &[("file", "pkg/service.py")]).await?;
    let imports = body["imports"].as_array().unwrap();
    assert_eq!(imports.len(), 2);
    assert_eq!(imports[0]["line"], 1);
    assert!(imports[0]["target"].is_null(), "os is external");
    assert_eq!(imports[1]["line"], 2);
    assert!(imports[1]["target"]
        .as_str()
        .unwrap()
        .ends_with("pkg/util.py"));
    Ok(())
}

#[tokio::test]
async fn test_graph_modules_and_files() -> Result<()> {
    let (base, _dir) = setup_graph_server().await?;
    let body = get_graph(&base, "modules", &[]).await?;
    let edges = body["edges"].as_array().unwrap();
    assert_eq!(edges.len(), 1, "tests -> pkg: {body}");
    assert!(edges[0]["from"].as_str().unwrap().ends_with("tests"));
    assert_eq!(edges[0]["count"], 2);

    let body = get_graph(&base, "files", &[("q", "PKG/"), ("limit", "2")]).await?;
    assert_eq!(body["total"], 4);
    let files = body["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    assert!(
        files[0]["path"]
            .as_str()
            .unwrap()
            .ends_with("pkg/service.py"),
        "most connected first"
    );
    Ok(())
}

#[tokio::test]
async fn test_graph_unknown_file_is_404() -> Result<()> {
    let (base, _dir) = setup_graph_server().await?;
    let response = reqwest::Client::new()
        .get(format!("{base}/api/graph/neighborhood"))
        .query(&[("file", "no/such/file.py")])
        .send()
        .await?;
    assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
    Ok(())
}

// =============================================================================
// MCP (/mcp)
// =============================================================================

async fn mcp_call(base: &str, body: serde_json::Value) -> Result<(u16, serde_json::Value)> {
    let response = reqwest::Client::new()
        .post(format!("{base}/mcp"))
        .header("accept", "application/json, text/event-stream")
        .json(&body)
        .send()
        .await?;
    let status = response.status().as_u16();
    let text = response.text().await?;
    let value = if text.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_str(&text)?
    };
    Ok((status, value))
}

async fn mcp_tool(base: &str, name: &str, arguments: serde_json::Value) -> Result<(bool, String)> {
    let (status, body) = mcp_call(
        base,
        serde_json::json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}}),
    )
    .await?;
    assert_eq!(status, 200, "{body}");
    let result = &body["result"];
    Ok((
        result["isError"].as_bool().unwrap(),
        result["content"][0]["text"].as_str().unwrap().to_string(),
    ))
}

#[tokio::test]
async fn test_mcp_handshake_and_tool_list() -> Result<()> {
    let (base, _dir) = setup_graph_server().await?;
    let (status, body) = mcp_call(
        &base,
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-03-26", "capabilities": {},
            "clientInfo": {"name": "test", "version": "0"}}}),
    )
    .await?;
    assert_eq!(status, 200);
    assert_eq!(body["id"], 1);
    assert_eq!(body["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(body["result"]["serverInfo"]["name"], "fast_code_search");
    assert!(body["result"]["capabilities"]["tools"].is_object());

    // Notifications are accepted with no body.
    let (status, body) = mcp_call(
        &base,
        serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await?;
    assert_eq!(status, 202);
    assert!(body.is_null());

    let (_, body) = mcp_call(
        &base,
        serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    )
    .await?;
    let names: Vec<&str> = body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "search_code",
            "read_file",
            "file_dependencies",
            "change_impact",
            "diff_impact",
            "import_path",
            "dependency_overview",
            "list_branches",
            "index_status"
        ]
    );
    for tool in body["result"]["tools"].as_array().unwrap() {
        assert_eq!(tool["annotations"]["readOnlyHint"], true);
        assert_eq!(tool["inputSchema"]["type"], "object");
    }

    let (_, body) = mcp_call(
        &base,
        serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "no/such/method"}),
    )
    .await?;
    assert_eq!(body["error"]["code"], -32601);
    Ok(())
}

/// Feedback: MCP returned too few results, and an agent could never see
/// hit 101. `search_code` now pages with `offset`, defaults to 50 and allows
/// up to `mcp.max_limit` (1,000), and says the offset of the next page.
#[tokio::test]
async fn test_mcp_search_code_pages_with_offset() -> Result<()> {
    let (base, _dir) = setup_graph_server().await?;
    let hit_lines = |text: &str| -> Vec<String> {
        text.lines()
            .filter(|l| l.contains(".py:") && l.contains("import"))
            .map(String::from)
            .collect()
    };
    let (err, all) = mcp_tool(&base, "search_code", serde_json::json!({"query": "import"})).await?;
    assert!(!err, "{all}");
    let all = hit_lines(&all);
    assert!(all.len() >= 6, "{all:?}");

    let mut paged = Vec::new();
    let mut offset = 0;
    loop {
        let (err, text) = mcp_tool(
            &base,
            "search_code",
            serde_json::json!({"query": "import", "limit": 2, "offset": offset}),
        )
        .await?;
        assert!(!err, "{text}");
        let page = hit_lines(&text);
        paged.extend(page.clone());
        if offset > 0 {
            assert!(
                text.contains(&format!("showing {}-{}", offset + 1, offset + page.len())),
                "{text}"
            );
        }
        if !text.contains("more exist") {
            break;
        }
        offset += page.len();
        assert!(
            text.contains(&format!("call again with offset={offset}")),
            "{text}"
        );
    }
    assert_eq!(paged, all, "pages joined give the one long list");

    let (status, body) = mcp_call(
        &base,
        serde_json::json!({"jsonrpc": "2.0", "id": 9, "method": "tools/list"}),
    )
    .await?;
    assert_eq!(status, 200);
    let tools = body["result"]["tools"].as_array().unwrap();
    let search = tools.iter().find(|t| t["name"] == "search_code").unwrap();
    let props = &search["inputSchema"]["properties"];
    assert_eq!(props["limit"]["maximum"], 1000, "{props}");
    assert_eq!(props["limit"]["default"], 50, "{props}");
    assert!(props.get("offset").is_some(), "{props}");
    assert!(props.get("max_files").is_some(), "{props}");
    // Every search is ranked the same way: no ranking choice is offered,
    // and an old client that still sends one gets an answer.
    assert!(props.get("rank").is_none(), "{props}");
    let (err, text) = mcp_tool(
        &base,
        "search_code",
        serde_json::json!({"query": "import", "rank": "fast"}),
    )
    .await?;
    assert!(!err, "{text}");
    Ok(())
}

#[tokio::test]
async fn test_mcp_tools_answer_from_the_index() -> Result<()> {
    let (base, _dir) = setup_graph_server().await?;

    let (err, text) = mcp_tool(
        &base,
        "search_code",
        serde_json::json!({"query": "pkg.util"}),
    )
    .await?;
    assert!(!err, "{text}");
    assert!(text.contains("pkg/service.py:2:"), "{text}");

    let (err, text) = mcp_tool(
        &base,
        "read_file",
        serde_json::json!({"path": "pkg/service.py", "start_line": 2}),
    )
    .await?;
    assert!(!err, "{text}");
    assert!(text.contains("(lines 2-2 of 2)"), "{text}");
    assert!(text.contains("     2  import pkg.util"), "{text}");

    let (err, text) = mcp_tool(
        &base,
        "file_dependencies",
        serde_json::json!({"path": "pkg/service.py", "direction": "out"}),
    )
    .await?;
    assert!(!err, "{text}");
    assert!(text.contains("pkg/util.py  (imported at "), "{text}");
    assert!(text.contains("service.py:2)"), "{text}");
    assert!(!text.contains("Imported by"), "{text}");

    let (err, text) = mcp_tool(
        &base,
        "change_impact",
        serde_json::json!({"paths": ["pkg/util.py"]}),
    )
    .await?;
    assert!(!err, "{text}");
    assert!(
        text.contains("can affect 4 other files (2 tests, 2 other code)"),
        "{text}"
    );

    let (err, text) = mcp_tool(
        &base,
        "import_path",
        serde_json::json!({"from": "tests/test_api.py", "to": "pkg/util.py"}),
    )
    .await?;
    assert!(!err, "{text}");
    assert!(text.starts_with("3 imports from"), "{text}");

    let (err, text) = mcp_tool(&base, "dependency_overview", serde_json::json!({})).await?;
    assert!(!err, "{text}");
    assert!(
        text.contains("6 files in the import graph, in 2 folders"),
        "{text}"
    );
    assert!(text.contains("tests/ → "), "{text}");
    assert!(text.contains("pkg/: 2"), "{text}");

    // Imports that resolve to nothing are counted, and the broken one
    // written as a path into the project is called out.
    assert!(
        text.contains("3 imports resolve to no indexed file")
            && text.contains("1 of them are written as paths"),
        "{text}"
    );
    let modules = get_graph(&base, "modules", &[]).await?;
    assert_eq!(modules["unresolved_imports"], 3, "{modules}");
    assert_eq!(modules["unresolved_local"], 1, "{modules}");
    let (err, text) = mcp_tool(
        &base,
        "file_dependencies",
        serde_json::json!({"path": "pkg/api.py", "direction": "out"}),
    )
    .await?;
    assert!(!err, "{text}");
    assert!(
        text.contains("1 written as paths into the project"),
        "{text}"
    );
    assert!(text.contains("pkg/api.py:2  .missing"), "{text}");

    // A bad path is a tool error the model can read, not a protocol error.
    let (err, text) = mcp_tool(&base, "read_file", serde_json::json!({"path": "nope.py"})).await?;
    assert!(err);
    assert!(text.contains("not found"), "{text}");
    Ok(())
}

/// `POST /api/impact` and MCP `diff_impact`: a diff to `pkg/util.py`'s
/// `helper` lists the file that calls it, not the one that only imports
/// the module.
#[tokio::test]
async fn test_diff_impact_over_rest_and_mcp() -> Result<()> {
    let temp_dir = TempDir::new()?;
    let files = [
        ("pkg/__init__.py", ""),
        (
            "pkg/util.py",
            "def helper():\n    return 2\n\n\ndef other():\n    return 0\n",
        ),
        (
            "pkg/service.py",
            "from pkg.util import helper\n\n\ndef run():\n    return helper()\n",
        ),
        ("pkg/api.py", "import pkg.util\n\nX = pkg.util.other()\n"),
        (
            "tests/test_service.py",
            "# helper is tested through run\nfrom pkg.service import run\n",
        ),
    ];
    let engine: AppState = Arc::new(RwLock::new(SearchEngine::new()));
    {
        let mut eng = engine.write().unwrap();
        for (rel, content) in files {
            let path = temp_dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(&path, content)?;
            eng.index_file(path)?;
        }
        eng.resolve_imports();
    }
    let progress = Arc::new(RwLock::new(IndexingProgress::default()));
    let router = create_router(engine, progress, create_progress_broadcaster(), None);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("HTTP server failed");
    });
    let diff = "diff --git a/pkg/util.py b/pkg/util.py\n--- a/pkg/util.py\n+++ b/pkg/util.py\n@@ -1,2 +1,2 @@\n def helper():\n-    return 1\n+    return 2\n";

    let response = reqwest::Client::new()
        .post(format!("{base}/api/impact"))
        .json(&serde_json::json!({ "diff": diff }))
        .send()
        .await?;
    assert!(response.status().is_success(), "{}", response.status());
    let report: serde_json::Value = response.json().await?;
    let symbols = report["symbols"].as_array().unwrap();
    assert_eq!(symbols.len(), 1, "{report}");
    assert_eq!(symbols[0]["name"], "helper");
    assert_eq!(symbols[0]["change"], "modified");
    let users: Vec<&str> = symbols[0]["users"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["path"].as_str().unwrap())
        .collect();
    assert!(
        users.iter().any(|p| p.ends_with("pkg/service.py")),
        "{report}"
    );
    assert!(!users.iter().any(|p| p.ends_with("pkg/api.py")), "{report}");
    // The test file only names it in a comment: listed, last, as text.
    assert_eq!(report["total_files"], 2, "{report}");
    assert_eq!(symbols[0]["users"][1]["tier"], "text", "{report}");
    let service = &symbols[0]["users"][0];
    assert_eq!(service["tier"], "reference", "{report}");
    assert_eq!(service["lines"][0]["line"], 5, "{report}");

    // Not a diff: a 400 with the reason.
    let response = reqwest::Client::new()
        .post(format!("{base}/api/impact"))
        .json(&serde_json::json!({ "diff": "hello" }))
        .send()
        .await?;
    assert_eq!(response.status().as_u16(), 400);

    let (err, text) = mcp_tool(&base, "diff_impact", serde_json::json!({ "diff": diff })).await?;
    assert!(!err, "{text}");
    assert!(
        text.starts_with("1 changed symbol in 1 file; 2 other files use it."),
        "{text}"
    );
    assert!(text.contains("function helper  (modified)"), "{text}");
    assert!(text.contains("service.py  [reference]"), "{text}");
    assert!(text.contains("5: return helper()"), "{text}");
    assert!(text.contains("test_service.py  [text, test]"), "{text}");
    Ok(())
}

#[tokio::test]
async fn test_mcp_reports_index_freshness_when_not_watching() -> Result<()> {
    let temp_dir = TempDir::new()?;
    let root = temp_dir.path().canonicalize()?;
    let old = root.join("old.rs");
    std::fs::write(&old, "fn indexed_before() {}\n")?;
    let engine: AppState = Arc::new(RwLock::new(SearchEngine::new()));
    {
        let mut eng = engine.write().unwrap();
        eng.add_root_path(&root);
        eng.index_file(old.clone())?;
        // As the background indexer leaves it: synced a while ago, no watcher.
        eng.synced_at_ms = Some(fast_code_search::search::unix_now_ms() - 5 * 60_000);
    }
    let progress = Arc::new(RwLock::new(IndexingProgress::default()));
    let router = create_router(
        engine.clone(),
        progress,
        create_progress_broadcaster(),
        None,
    );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    // An agent writes a new file and edits the indexed one.
    std::fs::write(root.join("new.rs"), "fn written_after() {}\n")?;
    std::fs::write(&old, "fn indexed_before() { edited(); }\n")?;

    let (err, text) = mcp_tool(
        &base,
        "search_code",
        serde_json::json!({"query": "written_after"}),
    )
    .await?;
    assert!(!err, "{text}");
    assert!(text.starts_with("No matches"), "{text}");
    assert!(text.contains("synced with disk 5 min ago"), "{text}");
    assert!(text.contains("file watching is off"), "{text}");

    let (err, text) = mcp_tool(
        &base,
        "index_status",
        serde_json::json!({"paths": ["new.rs", "old.rs", "gone.rs"]}),
    )
    .await?;
    assert!(!err, "{text}");
    assert!(text.contains("1 files indexed."), "{text}");
    assert!(text.contains("file watching off"), "{text}");
    assert!(text.contains("new.rs: not indexed"), "{text}");
    assert!(text.contains("old.rs: stale"), "{text}");
    assert!(text.contains("gone.rs: not found"), "{text}");

    // The same facts over REST, for the web UI and `fcs`.
    let status: serde_json::Value = reqwest::get(format!("{base}/api/status?paths=new.rs;old.rs"))
        .await?
        .json()
        .await?;
    assert_eq!(status["index"]["watching"], false);
    assert!(status["index"]["synced_at_ms"].is_u64());
    assert_eq!(status["paths"][0]["state"], "not_indexed");
    assert_eq!(status["paths"][1]["state"], "stale");
    let search: serde_json::Value = reqwest::get(format!("{base}/api/search?q=indexed_before"))
        .await?
        .json()
        .await?;
    assert_eq!(search["index"]["watching"], false);

    // With a watcher running there is nothing to warn about.
    engine.write().unwrap().watching = true;
    let (_, text) = mcp_tool(
        &base,
        "search_code",
        serde_json::json!({"query": "written_after"}),
    )
    .await?;
    assert!(!text.contains("watching is off"), "{text}");
    Ok(())
}

#[tokio::test]
async fn test_mcp_rejects_foreign_browser_origins() -> Result<()> {
    let (base, _dir) = setup_graph_server().await?;
    let post = |origin: &'static str| {
        reqwest::Client::new()
            .post(format!("{base}/mcp"))
            .header("origin", origin)
            .json(&serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
            .send()
    };
    assert_eq!(post("https://evil.example").await?.status(), 403);
    assert_eq!(post("http://localhost:5173").await?.status(), 200);
    let get = reqwest::get(format!("{base}/mcp")).await?;
    assert_eq!(get.status(), 405);
    Ok(())
}

// =============================================================================
// Single-port mode (server.single_port): gRPC on the web port
// =============================================================================

/// gRPC (search and health), the web UI, REST and MCP all answer on one
/// port, each from its own handler, when the web router is wrapped with
/// `web::with_grpc` as `server.single_port` does.
#[tokio::test]
async fn test_single_port_serves_grpc_ui_rest_and_mcp() -> Result<()> {
    let temp_dir = TempDir::new()?;
    std::fs::write(temp_dir.path().join("test_file.rs"), RUST_TEST_FILE)?;
    let engine: AppState = Arc::new(RwLock::new(SearchEngine::new()));
    engine
        .write()
        .unwrap()
        .index_file(temp_dir.path().join("test_file.rs"))?;
    let progress = Arc::new(RwLock::new(IndexingProgress::default()));

    let (health_reporter, health_service) = tonic_health::server::health_reporter();
    health_reporter
        .set_serving::<fast_code_search::server::search_proto::code_search_server::CodeSearchServer<
            fast_code_search::server::CodeSearchService,
        >>()
        .await;
    let grpc = tonic::service::Routes::new(health_service)
        .add_service(create_server_with_engine(engine.clone()));
    let web = create_router(engine, progress, create_progress_broadcaster(), None);
    let router = fast_code_search::web::with_grpc(web, grpc, Duration::from_secs(30));

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    // gRPC search, over HTTP/2 on the shared port.
    let mut client = CodeSearchClient::connect(url.clone()).await?;
    let request = SearchRequest {
        query: "find_me_in_search".to_string(),
        max_results: 10,
        ..Default::default()
    };
    let mut stream = client.search(request).await?.into_inner();
    let mut results = vec![];
    while let Some(r) = stream.message().await? {
        results.push(r);
    }
    assert!(
        results.iter().any(|r| r.file_path.contains("test_file.rs")),
        "gRPC search on the shared port: {results:?}"
    );

    // Standard gRPC health check.
    let channel = tonic::transport::Channel::from_shared(url.clone())?
        .connect()
        .await?;
    let mut health = tonic_health::pb::health_client::HealthClient::new(channel);
    let status = health
        .check(tonic_health::pb::HealthCheckRequest {
            service: String::new(),
        })
        .await?
        .into_inner()
        .status;
    assert_eq!(
        status,
        tonic_health::pb::health_check_response::ServingStatus::Serving as i32
    );

    // Web UI, REST and MCP on the same port, over HTTP/1.1.
    let http = reqwest::Client::new();
    let page = http.get(format!("{url}/")).send().await?;
    assert!(page.status().is_success());
    assert!(page.text().await?.contains("<html"), "web UI page");
    let body: serde_json::Value = http
        .get(format!("{url}/api/search"))
        .query(&[("q", "find_me_in_search")])
        .send()
        .await?
        .json()
        .await?;
    assert!(body["total_results"].as_u64().unwrap_or(0) > 0, "{body}");
    let mcp: serde_json::Value = http
        .post(format!("{url}/mcp"))
        .header("accept", "application/json, text/event-stream")
        .json(&serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                       "clientInfo": {"name": "test", "version": "0"}}
        }))
        .send()
        .await?
        .json()
        .await?;
    assert!(
        mcp["result"]["serverInfo"].is_object(),
        "MCP initialize: {mcp}"
    );
    Ok(())
}

/// `/api/symbols` and `/api/outline`: what an editor's workspace symbol
/// search and outline need (name, kind, container, LSP ranges).
#[tokio::test]
async fn test_symbols_and_outline_endpoints() -> Result<()> {
    let temp_dir = TempDir::new()?;
    let src = "class Model:\n    def save(self):\n        pass\n\ndef save_all():\n    pass\n";
    let path = temp_dir.path().join("app/model.py");
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::write(&path, src)?;
    let engine: AppState = Arc::new(RwLock::new(SearchEngine::new()));
    {
        let mut eng = engine.write().unwrap();
        eng.index_file(&path)?;
        eng.finalize();
    }
    let progress = Arc::new(RwLock::new(IndexingProgress::default()));
    let router = create_router(engine, progress, create_progress_broadcaster(), None);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = reqwest::Client::new();

    let body: serde_json::Value = client
        .get(format!("{base}/api/symbols"))
        .query(&[("q", "save"), ("max", "1")])
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(body["total"], 2, "{body}");
    assert_eq!(body["next_offset"], 1, "{body}");
    let save = &body["symbols"][0];
    assert_eq!(save["name"], "save", "exact name first: {body}");
    assert_eq!(save["kind"], "method");
    assert_eq!(save["lsp_kind"], 6);
    assert_eq!(save["container"], "Model");
    assert_eq!(save["line"], 2);
    assert_eq!(
        save["selection_range"],
        serde_json::json!({"start": {"line": 1, "character": 8}, "end": {"line": 1, "character": 12}})
    );
    assert!(save["file_path"]
        .as_str()
        .unwrap()
        .ends_with("app/model.py"));

    let bad = client
        .get(format!("{base}/api/symbols"))
        .query(&[("q", "save"), ("kind", "widget")])
        .send()
        .await?;
    assert_eq!(bad.status(), 400);

    let outline: serde_json::Value = client
        .get(format!("{base}/api/outline"))
        .query(&[("file", "app/model.py")])
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(outline["total"], 3, "{outline}");
    assert_eq!(outline["symbols"][0]["name"], "Model");
    assert_eq!(
        outline["symbols"][0]["range"],
        serde_json::json!({"start": {"line": 0, "character": 0}, "end": {"line": 2, "character": 12}})
    );
    assert_eq!(outline["symbols"][0]["children"][0]["name"], "save");
    assert_eq!(outline["symbols"][1]["name"], "save_all");

    // An unsaved buffer: the posted text, not the file on disk.
    let posted: serde_json::Value = client
        .post(format!("{base}/api/outline"))
        .json(&serde_json::json!({"file": "app/model.py", "content": "def fresh():\n    pass\n"}))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(posted["symbols"][0]["name"], "fresh", "{posted}");

    let missing = client
        .get(format!("{base}/api/outline"))
        .query(&[("file", "nope.py")])
        .send()
        .await?;
    assert_eq!(missing.status(), 404);
    Ok(())
}

// =============================================================================
// Long lines (minified files)
// =============================================================================

/// A file with a 2 MB line between two hits, and a 1 MB one-line bundle.
async fn setup_long_line_server() -> Result<(String, TempDir)> {
    let temp_dir = TempDir::new()?;
    let files = [
        (
            "embed.py",
            format!(
                "def long_needle(x):\n    BLOB = '{}'\n    return long_needle(x)\n",
                "A".repeat(2_000_000)
            ),
        ),
        (
            "bundle.min.js",
            format!(
                "{}long_needle{}\n",
                "a;".repeat(250_000),
                "b;".repeat(250_000)
            ),
        ),
    ];
    let engine: AppState = Arc::new(RwLock::new(SearchEngine::new()));
    {
        let mut eng = engine.write().unwrap();
        for (rel, content) in &files {
            let path = temp_dir.path().join(rel);
            std::fs::write(&path, content)?;
            eng.index_file(path)?;
        }
        eng.finalize();
    }
    let progress = Arc::new(RwLock::new(IndexingProgress::default()));
    let router = create_router(engine, progress, create_progress_broadcaster(), None);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("HTTP server failed");
    });
    Ok((format!("http://{}", addr), temp_dir))
}

/// Every hit on or next to a multi-megabyte line is returned, but no line
/// in the response is longer than `search.max_line_bytes` (500) plus its
/// ellipses, and each cut line says how long it is. Context lines used to
/// be sent whole: 4 hits in minified files made a 17 MB response.
#[tokio::test]
async fn test_http_long_lines_are_cut_and_marked() -> Result<()> {
    let (base, _dir) = setup_long_line_server().await?;
    let client = reqwest::Client::new();
    let response = client
        .get(format!("{base}/api/search"))
        .query(&[("q", "long_needle"), ("context", "1")])
        .send()
        .await?;
    assert_eq!(response.status(), 200);
    let text = response.text().await?;
    assert!(text.len() < 20_000, "response is {} bytes", text.len());
    let body: serde_json::Value = serde_json::from_str(&text)?;
    let results = body["results"].as_array().unwrap();
    assert_eq!(results.len(), 3, "every hit is kept: {body}");
    for r in results {
        let content = r["content"].as_str().unwrap();
        let (s, e) = (
            r["match_start"].as_u64().unwrap() as usize,
            r["match_end"].as_u64().unwrap() as usize,
        );
        assert_eq!(&content[s..e], "long_needle");
        let ctx = r["context_lines"].as_array().unwrap();
        for line in ctx {
            assert!(line.as_str().unwrap().len() <= 506);
        }
        let path = r["file_path"].as_str().unwrap();
        if path.ends_with("bundle.min.js") {
            assert_eq!(r["content_truncated"], true);
            assert_eq!(r["line_bytes"], 1_000_000 + "long_needle".len());
            assert_eq!(r["context_line_bytes"][0], r["line_bytes"]);
            // The match line in the context is the window around the hit.
            assert_eq!(ctx[0].as_str().unwrap(), content);
        } else {
            assert_eq!(r["content_truncated"], false);
            assert!(r.get("line_bytes").is_none(), "{r}");
            let cut = r["context_line_bytes"].as_array().unwrap();
            assert_eq!(cut.len(), ctx.len());
            assert!(cut.contains(&serde_json::json!(2_000_000 + "    BLOB = ''".len())));
            assert!(cut.contains(&serde_json::Value::Null));
        }
    }

    // The hover endpoint cuts the same way.
    let body: serde_json::Value = client
        .get(format!("{base}/api/context"))
        .query(&[("file", "embed.py"), ("line", "1"), ("context", "5")])
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(body["lines"].as_array().unwrap().len(), 3);
    assert!(body["lines"][1].as_str().unwrap().len() <= 503);
    assert_eq!(body["line_bytes"][1], 2_000_000 + "    BLOB = ''".len());
    assert_eq!(body["line_bytes"][0], serde_json::Value::Null);

    // The whole file is still one request away.
    let body: serde_json::Value = client
        .get(format!("{base}/api/file"))
        .query(&[("file", "bundle.min.js")])
        .send()
        .await?
        .json()
        .await?;
    assert!(body["content"].as_str().unwrap().len() > 500_000);
    Ok(())
}

/// MCP `search_code` shows the cut, with and without context.
#[tokio::test]
async fn test_mcp_long_lines_are_cut_and_marked() -> Result<()> {
    let (base, _dir) = setup_long_line_server().await?;
    for context in [0, 1] {
        let (is_error, text) = mcp_tool(
            &base,
            "search_code",
            serde_json::json!({"query": "long_needle", "context": context}),
        )
        .await?;
        assert!(!is_error, "{text}");
        assert!(
            text.len() < 10_000,
            "context {context}: {} bytes",
            text.len()
        );
        assert!(text.contains("[line cut: 1000011 bytes in full]"), "{text}");
        if context > 0 {
            assert!(text.contains("[line cut: 2000013 bytes in full]"), "{text}");
        }
        assert_eq!(text.matches("long_needle").count() >= 3, true, "{text}");
    }
    Ok(())
}
