//! End-to-end tests for the `fcs` command-line client: against a live
//! router (server mode), against a saved index (offline mode), and the
//! failure paths (no server, bad regex), checking grep's exit codes.

use anyhow::Result;
use fast_code_search::config::IndexerConfig;
use fast_code_search::search::{create_progress_broadcaster, IndexingProgress, SearchEngine};
use fast_code_search::web::{create_router_with_options, AppState, RouterOptions};
use std::process::Command;
use std::sync::{Arc, RwLock};
use tempfile::TempDir;
use tokio::net::TcpListener;

const RUST_FILE: &str = "fn main() {\n    helper_target(1);\n}\n\nfn helper_target(x: i32) -> i32 {\n    x + 1\n}\n// TODO: cli_marker_token here\n";
const PY_FILE: &str = "def py_thing():\n    return helper_target()\n";

fn fcs() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_fcs"));
    // Keep the machine's own configuration out of the tests.
    c.env_remove("FCS_CONFIG")
        .env_remove("FCS_SERVER")
        .env("NO_COLOR", "1");
    c
}

fn corpus() -> Result<(TempDir, SearchEngine)> {
    let temp = TempDir::new()?;
    let root = temp.path().join("proj");
    std::fs::create_dir_all(root.join("src"))?;
    std::fs::write(root.join("src/main.rs"), RUST_FILE)?;
    std::fs::write(root.join("src/util.py"), PY_FILE)?;
    let mut engine = SearchEngine::new();
    engine.add_root_path(&root);
    engine.index_file(root.join("src/main.rs"))?;
    engine.index_file(root.join("src/util.py"))?;
    engine.finalize();
    Ok((temp, engine))
}

async fn serve(engine: SearchEngine) -> Result<String> {
    let engine: AppState = Arc::new(RwLock::new(engine));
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
    Ok(format!("http://{addr}"))
}

fn run(cmd: &mut Command) -> (i32, String, String) {
    let out = cmd.output().expect("run fcs");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_against_server_uses_grep_exit_codes_and_vimgrep_output() -> Result<()> {
    let (_temp, engine) = corpus()?;
    let url = serve(engine).await?;

    let (code, out, err) = run(fcs().args(["--server", &url, "helper_target"]));
    assert_eq!(code, 0, "stderr: {err}");
    // Piped stdout: path:line:col:text, one per hit.
    assert!(
        out.contains("proj/src/main.rs:2:5:    helper_target(1);"),
        "{out}"
    );
    assert!(
        out.contains("proj/src/main.rs:5:4:fn helper_target(x: i32) -> i32 {"),
        "{out}"
    );
    assert!(out.contains("proj/src/util.py:2:"), "{out}");

    let (code, out, _) = run(fcs().args(["--server", &url, "no_such_token_anywhere"]));
    assert_eq!(code, 1);
    assert!(out.is_empty());

    let (code, _, err) = run(fcs().args(["--server", &url, "-e", "[unclosed"]));
    assert_eq!(code, 2);
    assert!(err.contains("Invalid regex"), "{err}");
    Ok(())
}

/// A machine with no CA certificates (a minimal container without the
/// ca-certificates package, as the v0.26.0 release smoke found on Debian 11
/// and Ubuntu 20.04) can still talk to a plain-http server. Pointing
/// SSL_CERT_FILE and SSL_CERT_DIR at empty places gives the TLS setup no
/// system roots, as on such a machine.
#[cfg(all(unix, not(target_vendor = "apple")))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn searches_a_plain_http_server_without_system_ca_certificates() -> Result<()> {
    let (temp, engine) = corpus()?;
    let url = serve(engine).await?;
    let empty_file = temp.path().join("no-certs.pem");
    std::fs::write(&empty_file, "")?;
    let empty_dir = temp.path().join("no-certs");
    std::fs::create_dir_all(&empty_dir)?;

    let (code, out, err) = run(fcs()
        .env("SSL_CERT_FILE", &empty_file)
        .env("SSL_CERT_DIR", &empty_dir)
        .args(["--server", &url, "helper_target"]));
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("proj/src/main.rs:2:5:"), "{out}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warns_when_the_server_is_not_watching_for_changes() -> Result<()> {
    let (_temp, mut engine) = corpus()?;
    engine.synced_at_ms = Some(fast_code_search::search::unix_now_ms() - 2 * 3_600_000);
    let url = serve(engine).await?;

    let (code, _, err) = run(fcs().args(["--server", &url, "helper_target"]));
    assert_eq!(code, 0, "stderr: {err}");
    assert!(err.contains("synced with disk 2 h 0 min ago"), "{err}");
    assert!(err.contains("file watching is off"), "{err}");

    let (_, _, err) = run(fcs().args(["--server", &url, "-q", "helper_target"]));
    assert!(!err.contains("watching"), "{err}");

    let (code, out, _) = run(fcs().args(["--server", &url, "status"]));
    assert_eq!(code, 0);
    assert!(
        out.contains("index last synced with disk 2 h 0 min ago"),
        "{out}"
    );
    assert!(out.contains("file watching off"), "{out}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn modes_flags_and_formats() -> Result<()> {
    let (_temp, engine) = corpus()?;
    let url = serve(engine).await?;

    // References: the two call sites, not the definition.
    let (code, out, _) = run(fcs().args(["--server", &url, "refs", "helper_target"]));
    assert_eq!(code, 0);
    assert!(out.contains("main.rs:2:"), "{out}");
    assert!(out.contains("util.py:2:"), "{out}");
    assert!(!out.contains("main.rs:5:"), "{out}");

    // Symbols: the definition only.
    let (code, out, _) = run(fcs().args(["--server", &url, "symbols", "helper_target"]));
    assert_eq!(code, 0);
    assert!(out.contains("main.rs:5:"), "{out}");
    assert!(!out.contains("main.rs:2:"), "{out}");

    // Glob filter and files-only.
    let (code, out, _) = run(fcs().args(["--server", &url, "-l", "-g", "*.py", "helper_target"]));
    assert_eq!(code, 0);
    assert_eq!(out.trim(), "proj/src/util.py");

    // Regex + JSON.
    let (code, out, _) = run(fcs().args(["--server", &url, "--json", "-e", r"fn\s+\w+\("]));
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&out)?;
    assert!(
        v["results"]
            .as_array()
            .map(|a| a.len() >= 2)
            .unwrap_or(false),
        "{out}"
    );

    // Context and grouped format.
    let (code, out, _) = run(fcs().args([
        "--server",
        &url,
        "--format",
        "grouped",
        "-C",
        "1",
        "cli_marker_token",
    ]));
    assert_eq!(code, 0);
    assert!(out.starts_with("proj/src/main.rs\n"), "{out}");
    assert!(
        out.contains("    8: // TODO: cli_marker_token here"),
        "{out}"
    );
    assert!(out.contains("    7  }"), "{out}");
    Ok(())
}

#[test]
fn offline_search_reads_the_saved_index() -> Result<()> {
    let (temp, engine) = corpus()?;
    let root = temp.path().join("proj");
    let index_path = temp.path().join("index.fcsidx");
    let config = IndexerConfig {
        paths: vec![root.to_string_lossy().to_string()],
        index_path: Some(index_path.to_string_lossy().to_string()),
        ..Default::default()
    };
    engine.save_index(&index_path, &config)?;
    let cfg_path = temp.path().join("fcs.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "[indexer]\npaths = [{:?}]\nindex_path = {:?}\n",
            root.to_string_lossy(),
            index_path.to_string_lossy()
        ),
    )?;

    // Explicit offline, index from the config.
    let (code, out, err) = run(fcs().args([
        "--offline",
        "--config",
        cfg_path.to_str().unwrap(),
        "helper_target",
    ]));
    assert_eq!(code, 0, "stderr: {err}");
    // Piped output gives paths that open from here: the test's folder is
    // outside the root, so they are absolute (native separators).
    let main_rs = root.join("src").join("main.rs");
    assert!(out.contains(&format!("{}:5:", main_rs.display())), "{out}");
    assert!(err.contains("loaded 2 files"), "{err}");

    // Absolute paths map the root name back to the configured directory.
    let (code, out, _) = run(fcs().args([
        "--offline",
        "--absolute",
        "--config",
        cfg_path.to_str().unwrap(),
        "-l",
        "py_thing",
    ]));
    assert_eq!(code, 0);
    assert_eq!(
        out.trim(),
        root.join("src").join("util.py").to_string_lossy()
    );

    // Unreachable server + configured index: falls back with a note.
    let (code, out, err) = run(fcs().args([
        "--server",
        "http://127.0.0.1:1",
        "--config",
        cfg_path.to_str().unwrap(),
        "py_thing",
    ]));
    assert_eq!(code, 0, "stderr: {err}");
    assert!(err.contains("not reachable"), "{err}");
    assert!(out.contains("util.py:1:"), "{out}");

    // --no-offline turns that into an error with instructions.
    let (code, _, err) = run(fcs().args([
        "--server",
        "http://127.0.0.1:1",
        "--no-offline",
        "--config",
        cfg_path.to_str().unwrap(),
        "py_thing",
    ]));
    assert_eq!(code, 2);
    assert!(err.contains("cannot reach the search server"), "{err}");
    assert!(err.contains("RUN-AT-STARTUP"), "{err}");
    Ok(())
}

#[test]
fn no_server_and_no_index_is_an_error_and_status_reports_it() -> Result<()> {
    let temp = TempDir::new()?;
    let cfg_path = temp.path().join("fcs.toml");
    std::fs::write(&cfg_path, "[indexer]\npaths = []\n")?;
    let (code, _, err) = run(fcs().args([
        "--server",
        "http://127.0.0.1:1",
        "--config",
        cfg_path.to_str().unwrap(),
        "anything",
    ]));
    assert_eq!(code, 2);
    assert!(err.contains("cannot reach the search server"), "{err}");

    let (code, out, _) = run(fcs().args([
        "--server",
        "http://127.0.0.1:1",
        "--config",
        cfg_path.to_str().unwrap(),
        "status",
    ]));
    assert_eq!(code, 0);
    assert!(out.contains("not reachable"), "{out}");
    Ok(())
}

#[test]
fn help_and_usage_errors() {
    let (code, out, _) = run(fcs().arg("--help"));
    assert_eq!(code, 0);
    assert!(out.contains("fcs QUERY"), "{out}");
    let (code, _, err) = run(fcs().arg("--no-such-flag"));
    assert_eq!(code, 2);
    assert!(err.contains("unexpected argument"), "{err}");
    let (code, _, _) = run(&mut fcs());
    assert_eq!(code, 2, "no query is a usage error");
}

/// `fcs check` indexes a folder in memory and compares made-up queries with
/// ripgrep (skipped with a note where rg is not installed): no server, no
/// configuration, exit 0 when fcs agrees.
#[test]
fn check_compares_generated_queries_with_ripgrep() -> Result<()> {
    let temp = TempDir::new()?;
    let root = temp.path().join("proj");
    std::fs::create_dir_all(root.join("src"))?;
    std::fs::write(root.join("src/main.rs"), RUST_FILE)?;
    std::fs::write(root.join("src/util.py"), PY_FILE)?;
    std::fs::write(root.join("notes.txt"), "Gaſt, 300 \u{212A}, 5 µs\n")?;
    let out = fcs()
        .current_dir(temp.path())
        .args([
            "check",
            "proj",
            "--no-graph",
            "--queries",
            "30",
            "--seed",
            "1",
        ])
        .output()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert!(stdout.starts_with("# fcs check"), "{stdout}");
    assert!(
        stdout.contains("**0 differ** from `rg -F`") || stdout.contains("Skipped: ripgrep"),
        "{stdout}"
    );
    Ok(())
}

/// A small Python project with an import graph: util is imported by
/// service and a test, service by api, api by another test.
fn graph_corpus() -> Result<(TempDir, SearchEngine)> {
    let temp = TempDir::new()?;
    let root = temp.path().join("proj");
    // The root must exist before it is added: it is canonicalized then
    // (macOS's temp folder is under /var, a symlink to /private/var).
    std::fs::create_dir_all(&root)?;
    let files = [
        ("pkg/__init__.py", ""),
        ("pkg/util.py", "def helper():\n    return 1\n"),
        ("pkg/service.py", "import os\nimport pkg.util\n"),
        ("pkg/api.py", "import pkg.service\n"),
        ("tests/test_api.py", "import pkg.api\n"),
        ("tests/test_util.py", "import pkg.util\n"),
    ];
    let mut engine = SearchEngine::new();
    engine.add_root_path(&root);
    for (rel, content) in files {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, content)?;
        engine.index_file(path)?;
    }
    engine.resolve_imports();
    engine.finalize();
    Ok((temp, engine))
}

async fn mcp_text(url: &str, name: &str, arguments: serde_json::Value) -> Result<String> {
    let body: serde_json::Value = reqwest::Client::new()
        .post(format!("{url}/mcp"))
        .json(
            &serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}}),
        )
        .send()
        .await?
        .json()
        .await?;
    Ok(body["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string())
}

/// `fcs read`, `fcs graph …` and `fcs status PATH` answer what the MCP
/// tools answer, in the same words.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_search_mcp_tools_have_cli_twins() -> Result<()> {
    let (_temp, engine) = graph_corpus()?;
    let url = serve(engine).await?;
    let cli = |args: &[&str]| {
        let mut c = fcs();
        c.args(["--server", &url]).args(args);
        run(&mut c)
    };

    // read: a hit's path:line:col pastes as it is.
    let (code, out, err) = cli(&["read", "pkg/service.py:2:1"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out,
        "proj/pkg/service.py (lines 2-2 of 2)\n     2  import pkg.util\n"
    );
    let (code, out, _) = cli(&["read", "pkg/service.py", "-n", "1"]);
    assert_eq!(code, 0);
    assert!(
        out.ends_with("… 1 more lines; continue with --start 2\n"),
        "{out}"
    );
    let (code, _, err) = cli(&["read", "pkg/nothing.py"]);
    assert_eq!(code, 2);
    assert!(err.contains("File not found"), "{err}");

    // graph affected == MCP change_impact, but for how to raise the limit.
    let (code, out, err) = cli(&["graph", "affected", "pkg/util.py"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("can affect 4 other files (2 tests, 2 other code)"),
        "{out}"
    );
    let mcp = mcp_text(
        &url,
        "change_impact",
        serde_json::json!({"paths": ["pkg/util.py"]}),
    )
    .await?;
    assert_eq!(out, mcp);
    let (_, out, _) = cli(&["graph", "affected", "pkg/util.py", "--limit", "1"]);
    assert!(
        out.contains("… 1 more (raise --limit to see them)"),
        "{out}"
    );
    let (code, _, _) = cli(&["graph", "affected", "tests/test_api.py"]);
    assert_eq!(code, 1, "nothing imports a test");

    // graph deps == MCP file_dependencies.
    let (code, out, _) = cli(&["graph", "deps", "pkg/service.py"]);
    assert_eq!(code, 0);
    assert!(
        out.contains("proj/pkg/util.py  (imported at proj/pkg/service.py:2)"),
        "{out}"
    );
    let mcp = mcp_text(
        &url,
        "file_dependencies",
        serde_json::json!({"path": "pkg/service.py"}),
    )
    .await?;
    assert_eq!(out, mcp);

    // graph path and overview == import_path and dependency_overview.
    let (code, out, _) = cli(&["graph", "path", "tests/test_api.py", "pkg/util.py"]);
    assert_eq!(code, 0);
    assert!(
        out.starts_with("3 imports from proj/tests/test_api.py to proj/pkg/util.py"),
        "{out}"
    );
    let mcp = mcp_text(
        &url,
        "import_path",
        serde_json::json!({"from": "tests/test_api.py", "to": "pkg/util.py"}),
    )
    .await?;
    assert_eq!(out, mcp);
    let (code, out, _) = cli(&["graph", "overview"]);
    assert_eq!(code, 0);
    let mcp = mcp_text(&url, "dependency_overview", serde_json::json!({})).await?;
    assert_eq!(out, mcp);

    // status PATH: is a file indexed.
    let (code, out, _) = cli(&["status", "pkg/util.py", "pkg/new.py"]);
    assert_eq!(code, 0);
    assert!(out.contains("pkg/util.py: current"), "{out}");
    assert!(out.contains("pkg/new.py: not found"), "{out}");

    // --json gives the REST answer.
    let (code, out, _) = cli(&["--json", "graph", "affected", "pkg/util.py"]);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&out)?;
    assert_eq!(v["affected"], 4);
    assert_eq!(v["tests_total"], 2);

    // They need the server.
    let (code, _, err) = cli(&["--offline", "graph", "overview"]);
    assert_eq!(code, 2);
    assert!(err.contains("needs the server"), "{err}");
    Ok(())
}
