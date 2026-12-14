//! `/mcp`: the index as a Model Context Protocol server, so a coding agent
//! can search, read and walk the import graph through one read-only
//! interface.
//!
//! Transport is MCP's streamable HTTP in its simplest form: the client
//! POSTs a JSON-RPC message and gets the JSON response back in the body
//! (no server-initiated messages, so no SSE stream and no session to keep).
//! `fcs mcp` bridges stdio-only clients to this endpoint.
//!
//! The tools call the same handlers as the REST API, so they share its
//! search permits, deadlines and limits. Their output is plain text laid
//! out for a model to read: root-relative paths, `path:line` citations,
//! sorted lists capped at a limit with a note saying what was left out.

use super::api::{self, ApiError, ApiQuery};
use super::graph;
use super::WebState;
use axum::{
    body::Bytes,
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::de::DeserializeOwned;
use serde_json::{json, Map, Value};
use std::fmt::Write as _;

/// Protocol revisions this server speaks, newest first. A client asking for
/// another one is answered with the newest (it may then disconnect).
const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

use super::tool_text::{self, GRAPH_COVERAGE};

const INSTRUCTIONS: &str = "fast_code_search keeps a trigram index and a file-level import graph \
     of the codebase in memory, so these tools answer in milliseconds. Prefer search_code over \
     grep, read_file to read source with line numbers, file_dependencies and change_impact \
     before changing a file other code relies on, diff_impact on a diff to find the code that \
     uses what it changes, import_path to see how two files are \
     connected, and dependency_overview to get oriented in an unfamiliar repository. When file \
     watching is off, search_code says how old the index is; index_status tells whether files \
     you just wrote are indexed yet. Paths are \
     root-relative (`<root>/src/main.rs`, or `src/main.rs` when the server hides the root \
     folder's name), as every tool returns them. All tools are read-only.";

// ------------------------------------------------------------------ transport

/// `GET /mcp`: no server-to-client stream is offered.
pub async fn mcp_get() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "POST")],
        "This MCP endpoint takes JSON-RPC messages by POST and does not open an event stream.",
    )
        .into_response()
}

/// `POST /mcp`: one JSON-RPC message (or a batch) in, its response out.
pub async fn mcp_post(State(state): State<WebState>, headers: HeaderMap, body: Bytes) -> Response {
    if !origin_allowed(&headers, &state.cors_origins) {
        // The spec's DNS-rebinding guard: a web page must not be able to
        // drive a local server through the visitor's browser.
        return (StatusCode::FORBIDDEN, "Origin not allowed").into_response();
    }
    let message: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(rpc_error(Value::Null, -32700, &format!("Parse error: {e}"))),
            )
                .into_response()
        }
    };
    let reply = match message {
        Value::Array(batch) => {
            let mut out = Vec::new();
            for m in batch {
                if let Some(r) = handle(&state, m).await {
                    out.push(r);
                }
            }
            (!out.is_empty()).then_some(Value::Array(out))
        }
        m => handle(&state, m).await,
    };
    match reply {
        Some(r) => Json(r).into_response(),
        // Notifications and responses get no body.
        None => StatusCode::ACCEPTED.into_response(),
    }
}

/// No `Origin` (a non-browser client), a loopback origin, the server's own
/// origin, or one listed in `cors_origins`.
fn origin_allowed(headers: &HeaderMap, cors_origins: &[String]) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return true;
    };
    if cors_origins.iter().any(|o| o == "*" || o == origin) {
        return true;
    }
    let host = origin
        .split_once("://")
        .map_or(origin, |(_, rest)| rest)
        .trim_end_matches('/');
    let same_host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|h| h.eq_ignore_ascii_case(host));
    let name = if host.starts_with('[') {
        host.split_once(']')
            .map_or(host, |(n, _)| n)
            .trim_start_matches('[')
    } else {
        host.rsplit_once(':').map_or(host, |(n, _)| n)
    };
    same_host || matches!(name, "localhost" | "127.0.0.1" | "::1")
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

/// Answer one message; `None` for notifications and stray responses.
async fn handle(state: &WebState, message: Value) -> Option<Value> {
    let Value::Object(mut msg) = message else {
        return Some(rpc_error(Value::Null, -32600, "Invalid request"));
    };
    let id = msg.remove("id");
    let Some(method) = msg
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        if msg.contains_key("result") || msg.contains_key("error") {
            return None; // a response; this server never sends requests
        }
        return Some(rpc_error(
            id.unwrap_or(Value::Null),
            -32600,
            "Invalid request: no method",
        ));
    };
    let id = id?; // a notification (initialized, cancelled, …): nothing to say
    let params = msg.remove("params").unwrap_or(Value::Null);
    Some(match method.as_str() {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str);
            let version = asked
                .filter(|v| PROTOCOL_VERSIONS.contains(v))
                .unwrap_or(PROTOCOL_VERSIONS[0]);
            rpc_result(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {
                        "name": "fast_code_search",
                        "title": "fast_code_search",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "instructions": INSTRUCTIONS,
                }),
            )
        }
        "ping" => rpc_result(id, json!({})),
        "tools/list" => rpc_result(
            id,
            json!({ "tools": tool_definitions(&state.mcp_settings) }),
        ),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new()));
            match call_tool(state, name, args).await {
                Ok(text) => rpc_result(
                    id,
                    json!({"content": [{"type": "text", "text": text}], "isError": false}),
                ),
                Err(ToolError::Unknown) => rpc_error(id, -32602, &format!("Unknown tool: {name}")),
                // Failures the model can act on (bad path, bad regex, busy
                // server) come back as a tool result, per the spec.
                Err(ToolError::Failed(text)) => rpc_result(
                    id,
                    json!({"content": [{"type": "text", "text": text}], "isError": true}),
                ),
            }
        }
        _ => rpc_error(id, -32601, &format!("Method not found: {method}")),
    })
}

// --------------------------------------------------------------------- tools

enum ToolError {
    Unknown,
    Failed(String),
}

impl From<ApiError> for ToolError {
    fn from(e: ApiError) -> Self {
        ToolError::Failed(e.message)
    }
}

impl From<String> for ToolError {
    fn from(e: String) -> Self {
        ToolError::Failed(e)
    }
}

type ToolResult = Result<String, ToolError>;

/// The tools, with the limits from `[mcp]` in their schemas.
fn tool_definitions(m: &crate::config::McpConfig) -> Value {
    let read_only = json!({"readOnlyHint": true, "openWorldHint": false});
    let tool = |name: &str, title: &str, description: String, schema: Value| {
        json!({
            "name": name,
            "title": title,
            "description": description,
            "inputSchema": schema,
            "annotations": read_only,
        })
    };
    json!([
        tool(
            "search_code",
            "Search code",
            "Search the indexed code. Use instead of grep: it answers from an in-memory index. \
             In text mode `query` is a literal, like `rg -F`: several words are one phrase, and \
             quotes and a leading - are part of the text. Operators: file:PATTERN, -file:PATTERN, \
             lang:rust, case:yes, word:yes. deps / rdeps limit the search to a file and what it \
             imports / what imports it (Rust, Python, JS/TS), e.g. rdeps=src/a.rs:2 finds uses \
             among the code that could break when a.rs changes. With a branch layout, \
             a search covers the base only unless branch=NAME (the repository as that branch \
             sees it; branch=* for every branch) or changed=NAME (only the files the branch \
             changed) is given (list_branches names them). mode: text (default), regex (a Rust regex matched \
             per line), symbols (definitions only) or references (call sites and type mentions \
             of an identifier; kind:call, kind:type, kind:value or kind:attribute keeps one \
             kind, -kind:attribute drops one, and each hit says its kind). Text ignores case and regex does not, unless case_sensitive is \
             set. Returns path:line:column with the matching line; in text and regex mode, \
             files whose path matches the query (e.g. a pasted path) are listed first. \
             Every search is ranked: best matches first (definitions, exact case, whole words, \
             src/lib files and files many others import score higher), each file's hits together. \
             When more exist the result says the offset to pass for the next page."
                .to_string(),
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "What to search for."},
                    "mode": {"type": "string", "enum": ["text", "regex", "symbols", "references"], "default": "text"},
                    "include": {"type": "string", "description": "Semicolon-separated path globs to search within, e.g. src/**/*.rs;lib/**"},
                    "exclude": {"type": "string", "description": "Semicolon-separated path globs to skip."},
                    "limit": {"type": "integer", "minimum": 1, "maximum": m.max_limit, "default": m.default_limit, "description": "Hits to return."},
                    "offset": {"type": "integer", "minimum": 0, "default": 0, "description": "Skip this many hits, to page through a long result (the result says the next offset)."},
                    "max_files": {"type": "integer", "minimum": 0, "description": "Most candidate files to read, best first (0 or unset = the server's default). Raise it when a result says the file limit stopped the search."},
                    "context": {"type": "integer", "minimum": 0, "maximum": m.max_context_lines, "default": 0, "description": "Lines of context around each match."},
                    "case_sensitive": {"type": "boolean", "description": "Match case exactly (true) or ignore it (false). Default: text ignores case, regex matches it."},
                    "deps": {"type": "string", "description": "Only search these files and what they import: semicolon-separated PATH[:N] (N import hops, default 1; * for any distance). A leading - leaves those files out."},
                    "rdeps": {"type": "string", "description": "Only search these files and the files that import them (change impact): same form as deps."},
                    "branch": {"type": "string", "description": "Branch layout only (see list_branches): search the repository as these branches see it, semicolon-separated names or globs: each branch's own files plus the base's files at paths it does not hold. Same as branch:NAME in the query."},
                    "changed": {"type": "string", "description": "Branch layout only: search only these branches' own files (semicolon-separated names or globs; a leading - leaves them out). Same as changed:NAME in the query."}
                },
                "required": ["query"]
            }),
        ),
        tool(
            "read_file",
            "Read file",
            format!(
                "Read an indexed file with line numbers, so you can cite path:line. Reads \
                 {} lines from start_line by default, at most {}.",
                m.read_file_lines, m.max_read_file_lines
            ),
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Path as search results print it (a unique suffix such as src/main.rs also works)."},
                    "start_line": {"type": "integer", "minimum": 1, "default": 1},
                    "end_line": {"type": "integer", "minimum": 1, "description": "Last line to read (inclusive)."}
                },
                "required": ["path"]
            }),
        ),
        tool(
            "file_dependencies",
            "File dependencies",
            format!(
                "The files a file imports (out) and the files that import it (in), up to \
                 `depth` imports away, with the line of each direct import. Call it before \
                 changing a file's interface, or to find where something is used at file level. \
                 {GRAPH_COVERAGE}"
            ),
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "direction": {"type": "string", "enum": ["in", "out", "both"], "default": "both"},
                    "depth": {"type": "integer", "minimum": 1, "maximum": 4, "default": 1},
                    "limit": {"type": "integer", "minimum": 1, "maximum": m.graph_max_limit, "default": m.graph_default_limit, "description": "Files listed per level."}
                },
                "required": ["path"]
            }),
        ),
        tool(
            "change_impact",
            "Change impact",
            format!(
                "Every file that directly or transitively imports any of `paths`: what a \
                 change to them can break, nearest first, split into tests and other code. \
                 Call it before editing a widely used file to know which tests to run. \
                 {GRAPH_COVERAGE}"
            ),
            json!({
                "type": "object",
                "properties": {
                    "paths": {"type": "array", "items": {"type": "string"}, "minItems": 1},
                    "limit": {"type": "integer", "minimum": 1, "maximum": m.graph_max_limit, "default": m.graph_default_limit, "description": "Files listed in each group."}
                },
                "required": ["paths"]
            }),
        ),
        tool(
            "diff_impact",
            "Diff impact",
            "The files that use each function, class, method, type or constant a unified \
             diff (`git diff`) changes, finer than change_impact's file level. For each changed \
             symbol: the files that use it, best first, in tiers (reference = a recorded call \
             or type use, code = the name in code, text = only in strings or comments) with \
             the use lines. Functions and classes are traced through importers (Python, \
             JS/TS, Rust; renames followed); methods and fields by name among all importers, \
             files naming the class first; other languages by name across the index. Every \
             cap and gap is stated in the result. Call it before or after editing, on your \
             own diff, to find the code and tests to check."
                .to_string(),
            json!({
                "type": "object",
                "properties": {
                    "diff": {"type": "string", "description": "A unified diff, as `git diff` prints it."},
                    "root": {"type": "string", "description": "The repository folder the diff's paths are relative to, when known (absolute path on the server's machine)."},
                    "max_files": {"type": "integer", "minimum": 0, "default": MCP_IMPACT_FILES, "description": "Files listed per changed symbol (0 = all)."},
                    "max_lines": {"type": "integer", "minimum": 0, "default": MCP_IMPACT_LINES, "description": "Use lines listed per file (0 = all)."}
                },
                "required": ["diff"]
            }),
        ),
        tool(
            "import_path",
            "Import path",
            format!(
                "The shortest chain of imports from one file to another (or the other way \
                 round when there is none that way): how two parts of the code are connected. \
                 {GRAPH_COVERAGE}"
            ),
            json!({
                "type": "object",
                "properties": {
                    "from": {"type": "string"},
                    "to": {"type": "string"}
                },
                "required": ["from", "to"]
            }),
        ),
        tool(
            "dependency_overview",
            "Dependency overview",
            format!(
                "Orientation in an unfamiliar codebase: the most connected folders and how \
                 they import each other, import cycles between folders, and the hub files \
                 most of the code depends on. Optionally limited to folders under `directory`. \
                 {GRAPH_COVERAGE}"
            ),
            json!({
                "type": "object",
                "properties": {
                    "directory": {"type": "string", "description": "Only folders whose path contains this, e.g. src/search"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 200, "default": 30}
                }
            }),
        ),
        tool(
            "list_branches",
            "List branches",
            "With a branch layout (a folder whose child folders are branches of a base \
             tree, each holding only the files it changed): the branches, by name, with how \
             many files each holds. `query` is a glob over names (release-*) or text a name \
             contains. Paged: the result says the offset for the next page. Pass the names \
             to search_code's branch or changed."
                .to_string(),
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "A glob over branch names, or text a name contains (ignoring case). Empty: all."},
                    "limit": {"type": "integer", "minimum": 1, "maximum": api::MAX_BRANCH_PAGE, "default": api::DEFAULT_BRANCH_PAGE, "description": "Branches to return."},
                    "offset": {"type": "integer", "minimum": 0, "default": 0, "description": "Skip this many branches (the result says the next offset)."}
                }
            }),
        ),
        tool(
            "index_status",
            "Index status",
            "How current the index is: when it last synced with the files on disk and \
             whether file watching keeps it current. With watching off, search_code cannot \
             find text written after the last sync (read_file always reads the disk). Pass \
             `paths`, such as files you just wrote, to learn whether each is current, stale, \
             not indexed yet, or deleted."
                .to_string(),
            json!({
                "type": "object",
                "properties": {
                    "paths": {"type": "array", "items": {"type": "string"}, "maxItems": api::MAX_STATUS_PATHS, "description": "Paths as search results print them, relative to an indexed folder, or absolute."}
                }
            }),
        ),
    ])
}

async fn call_tool(state: &WebState, name: &str, args: Value) -> ToolResult {
    match name {
        "search_code" => search_code(state, parse(args)?).await,
        "read_file" => read_file(state, parse(args)?).await,
        "file_dependencies" => file_dependencies(state, parse(args)?).await,
        "change_impact" => change_impact(state, parse(args)?).await,
        "diff_impact" => diff_impact(state, parse(args)?).await,
        "import_path" => import_path(state, parse(args)?).await,
        "dependency_overview" => dependency_overview(state, parse(args)?).await,
        "index_status" => index_status(state, parse(args)?).await,
        "list_branches" => list_branches(state, parse(args)?).await,
        _ => Err(ToolError::Unknown),
    }
}

fn parse<T: DeserializeOwned>(args: Value) -> Result<T, ToolError> {
    serde_json::from_value(args).map_err(|e| ToolError::Failed(format!("Invalid arguments: {e}")))
}

/// Build a REST handler's query struct from JSON (they are all `Deserialize`).
fn query<T: DeserializeOwned>(v: Value) -> Result<ApiQuery<T>, ToolError> {
    serde_json::from_value(v)
        .map(ApiQuery)
        .map_err(|e| ToolError::Failed(format!("Invalid arguments: {e}")))
}

fn limit(asked: Option<usize>, default: usize, max: usize) -> usize {
    asked.unwrap_or(default).clamp(1, max)
}

// ------------------------------------------------------------- search_code

#[derive(serde::Deserialize)]
struct SearchArgs {
    query: String,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    include: String,
    #[serde(default)]
    exclude: String,
    limit: Option<usize>,
    #[serde(default)]
    offset: usize,
    #[serde(default)]
    max_files: Option<usize>,
    /// No longer in the schema: every search is ranked the same way.
    /// Still accepted so older clients that send it keep working.
    #[serde(default)]
    #[allow(dead_code)]
    rank: String,
    #[serde(default)]
    context: usize,
    #[serde(default)]
    case_sensitive: Option<bool>,
    #[serde(default)]
    deps: String,
    #[serde(default)]
    rdeps: String,
    #[serde(default)]
    branch: String,
    #[serde(default)]
    changed: String,
}

async fn search_code(state: &WebState, a: SearchArgs) -> ToolResult {
    if a.query.trim().is_empty() {
        return Err("query is empty".to_string().into());
    }
    let mode = a.mode.as_deref().unwrap_or("text");
    let (regex, symbols, references) = match mode {
        "text" => (false, false, false),
        "regex" => (true, false, false),
        "symbols" => (false, true, false),
        "references" => (false, false, true),
        other => {
            return Err(
                format!("Unknown mode {other:?}: use text, regex, symbols or references").into(),
            )
        }
    };
    let m = state.mcp_settings;
    let context = a.context.min(m.max_context_lines);
    let page = limit(a.limit, m.default_limit, m.max_limit);
    let mut params = json!({
        "q": a.query,
        "max": page,
        "offset": a.offset,
        "include": a.include,
        "exclude": a.exclude,
        "regex": regex,
        "symbols": symbols,
        "references": references,
        "context": context,
        "files": m.file_matches,
        "deps": a.deps,
        "rdeps": a.rdeps,
        "branch": a.branch,
        "changed": a.changed,
    });
    if let Some(c) = a.case_sensitive {
        params["case"] = json!(c);
    }
    if let Some(n) = a.max_files {
        params["max_files"] = json!(n);
    }
    let q = query(params)?;
    let Json(resp) = api::search_handler(State(state.clone()), q).await?;
    let mut out = String::new();
    // Files whose path matches come first: an agent pasting a path wants
    // the file, not lines that happen to mention it.
    if !resp.files.is_empty() {
        let total = resp.total_files.unwrap_or(resp.files.len());
        let _ = writeln!(
            out,
            "Files whose path matches ({total}{}):",
            if total > resp.files.len() {
                format!(", showing {}", resp.files.len())
            } else {
                String::new()
            }
        );
        for f in &resp.files {
            let _ = writeln!(out, "{}", f.file_path);
        }
        out.push('\n');
    }
    push_scope_note(&mut out, resp.scope.as_ref());
    if resp.results.is_empty() {
        let _ = writeln!(
            out,
            "No {}matches for {:?} ({mode} search).",
            if resp.files.is_empty() {
                ""
            } else {
                "content "
            },
            resp.query
        );
        push_limits_note(&mut out, &resp.limits_hit);
        push_freshness_note(&mut out, resp.index.as_ref());
        return Ok(out);
    }
    let total = match resp.total_matches {
        Some(n) => format!("{n} matches"),
        // The limits note below says why (a cap, a timeout, an index
        // still being built).
        None => "Many matches (total not known)".to_string(),
    };
    let shown = resp.results.len();
    let _ = writeln!(
        out,
        "{total}; showing {}{}.",
        if a.offset == 0 {
            shown.to_string()
        } else {
            format!("{}-{}", a.offset + 1, a.offset + shown)
        },
        if resp.has_more {
            format!(", more exist: call again with offset={}", a.offset + shown)
        } else {
            String::new()
        }
    );
    push_limits_note(&mut out, &resp.limits_hit);
    for r in &resp.results {
        let kind = match (r.match_type.as_ref(), r.reference_kind.as_deref()) {
            ("SYMBOL_DEFINITION", _) => "  [definition]".to_string(),
            ("SYMBOL_REFERENCE", Some(k)) => format!("  [reference: {k}]"),
            ("SYMBOL_REFERENCE", None) => "  [reference]".to_string(),
            _ => String::new(),
        };
        let kind = match r.hops {
            Some(1) => format!("{kind}  [1 hop]"),
            Some(h) => format!("{kind}  [{h} hops]"),
            None => kind.to_string(),
        };
        if r.line_number == 0 {
            let _ = writeln!(out, "{}  [file name matches]", r.file_path);
            continue;
        }
        match (&r.context_lines, r.context_start_line) {
            (Some(lines), Some(start)) if context > 0 => {
                let _ = writeln!(
                    out,
                    "\n{}:{}:{}{kind}",
                    r.file_path,
                    r.line_number,
                    r.match_column + 1
                );
                for (i, line) in lines.iter().enumerate() {
                    let n = start + i;
                    let mark = if n == r.line_number { '>' } else { ' ' };
                    let _ = writeln!(out, "{mark}{n:>6}  {line}");
                }
            }
            _ => {
                let _ = writeln!(
                    out,
                    "{}:{}:{}: {}{}{kind}",
                    r.file_path,
                    r.line_number,
                    r.match_column + 1,
                    r.content.trim_end(),
                    if r.content_truncated { " …" } else { "" }
                );
            }
        }
    }
    push_freshness_note(&mut out, resp.index.as_ref());
    Ok(out)
}

/// When no watcher keeps the index current, say how old it is, so an agent
/// that just wrote a file knows a miss may only mean "not indexed yet".
/// Name every limit that cut the search, so an agent never mistakes a
/// capped result for a complete one.
fn push_limits_note(out: &mut String, hits: &[super::api::LimitHitJson]) {
    for hit in hits {
        let _ = writeln!(out, "Results capped ({}): {}.", hit.limit, hit.detail);
    }
}

/// What a graph-scoped search searched, and whether the graph behind it
/// may be missing files.
fn push_scope_note(out: &mut String, scope: Option<&super::api::ScopeJson>) {
    let Some(scope) = scope else { return };
    if let Some(note) = &scope.note {
        let _ = writeln!(out, "Note: {note}.");
    }
    if scope.filters.is_empty() {
        return;
    }
    let files = scope
        .files
        .map(|n| format!("{n} file{}", if n == 1 { "" } else { "s" }))
        .unwrap_or_else(|| "all files but those".to_string());
    let _ = writeln!(out, "Searched {files} ({}).", scope.filters.join(" "));
    if scope.unresolved_local > 0 {
        let _ = writeln!(
            out,
            "The scope may be incomplete: {} project import(s) in it resolve to no file.",
            scope.unresolved_local
        );
    }
}

fn push_freshness_note(out: &mut String, index: Option<&crate::search::IndexFreshness>) {
    if let Some(note) = index.and_then(|f| f.note(crate::search::unix_now_ms())) {
        let _ = writeln!(
            out,
            "\n{note} read_file always shows the file as it is on disk now; index_status \
             with `paths` says whether specific files are indexed."
        );
    }
}

// ------------------------------------------------------------ index_status

#[derive(serde::Deserialize)]
struct StatusArgs {
    #[serde(default)]
    paths: Vec<String>,
}

async fn index_status(state: &WebState, a: StatusArgs) -> ToolResult {
    if a.paths.len() > api::MAX_STATUS_PATHS {
        return Err(format!("At most {} paths per call.", api::MAX_STATUS_PATHS).into());
    }
    let q = query(json!({ "paths": a.paths.join(";") }))?;
    let Json(st) = api::status_handler(State(state.clone()), q).await?;
    Ok(tool_text::index_status(
        &st,
        crate::search::unix_now_ms(),
        tool_text::MCP,
    ))
}

// ----------------------------------------------------------- list_branches

#[derive(serde::Deserialize)]
struct BranchArgs {
    #[serde(default)]
    query: String,
    limit: Option<usize>,
    #[serde(default)]
    offset: usize,
}

async fn list_branches(state: &WebState, a: BranchArgs) -> ToolResult {
    let mut q = json!({ "q": a.query, "offset": a.offset });
    if let Some(n) = a.limit {
        q["limit"] = json!(n);
    }
    let Json(r) = api::branches_handler(State(state.clone()), query(q)?).await?;
    Ok(tool_text::branches(&r, &a.query, tool_text::MCP))
}

// --------------------------------------------------------------- read_file

#[derive(serde::Deserialize)]
struct ReadArgs {
    path: String,
    start_line: Option<usize>,
    end_line: Option<usize>,
}

async fn read_file(state: &WebState, a: ReadArgs) -> ToolResult {
    let q = query(json!({ "file": a.path }))?;
    let Json(file) = api::file_handler(State(state.clone()), q).await?;
    let file: tool_text::FileJson = reshape(&file)?;
    let m = state.mcp_settings;
    Ok(tool_text::read_file(
        &file,
        a.start_line,
        a.end_line,
        m.read_file_lines,
        m.max_read_file_lines,
        tool_text::MCP,
    )?)
}

// ------------------------------------------------------- file_dependencies

#[derive(serde::Deserialize)]
struct DepsArgs {
    path: String,
    #[serde(default)]
    direction: Option<String>,
    depth: Option<usize>,
    limit: Option<usize>,
}

/// Re-read a handler's typed response through JSON (its fields are the API).
fn reshape<T: serde::Serialize, U: DeserializeOwned>(v: &T) -> Result<U, ToolError> {
    serde_json::to_value(v)
        .and_then(serde_json::from_value)
        .map_err(|e| ToolError::Failed(format!("Internal error: {e}")))
}

async fn file_dependencies(state: &WebState, a: DepsArgs) -> ToolResult {
    let sides = tool_text::Sides::parse(a.direction.as_deref().unwrap_or("both"))?;
    let depth = a.depth.unwrap_or(1).clamp(1, 4);
    let m = state.mcp_settings;
    let per_level = limit(a.limit, m.graph_default_limit, m.graph_max_limit);
    // One walk per side: a file in an import cycle is both an import and an
    // importer, and the both-sides neighbourhood would show it on one side only.
    let mut set: Option<tool_text::NeighborhoodJson> = None;
    for (wanted, side) in [
        (sides.imports(), "imports"),
        (sides.imported_by(), "imported_by"),
    ] {
        if !wanted {
            continue;
        }
        let q = query(json!({ "file": a.path, "depth": depth, "limit": per_level, "side": side }))?;
        let Json(resp) = graph::neighborhood_handler(State(state.clone()), q).await?;
        let part: tool_text::NeighborhoodJson = reshape(&resp)?;
        match &mut set {
            None => set = Some(part),
            Some(set) => {
                set.nodes
                    .extend(part.nodes.into_iter().filter(|n| n.depth != 0));
                set.hidden.extend(part.hidden);
            }
        }
    }
    let set = set.expect("Sides covers at least one side");
    // The line of each direct import, from the file itself.
    let imports = if sides.imports() {
        let q = query(json!({ "file": set.file }))?;
        match graph::imports_handler(State(state.clone()), q).await {
            Ok(Json(imports)) => Some(reshape::<_, tool_text::ImportsJson>(&imports)?),
            Err(_) => None,
        }
    } else {
        None
    };
    Ok(tool_text::file_dependencies(
        &set,
        imports.as_ref(),
        depth,
        sides,
    ))
}

// ----------------------------------------------------------- change_impact

#[derive(serde::Deserialize)]
struct ImpactArgs {
    paths: Vec<String>,
    limit: Option<usize>,
}

async fn change_impact(state: &WebState, a: ImpactArgs) -> ToolResult {
    if a.paths.iter().all(|p| p.trim().is_empty()) {
        return Err("paths is empty".to_string().into());
    }
    let mut params = json!({ "files": a.paths.join(";") });
    if let Some(n) = a.limit {
        params["limit"] = json!(n);
    }
    let Json(resp) = graph::change_impact_handler(State(state.clone()), query(params)?).await?;
    Ok(tool_text::change_impact(&resp, tool_text::MCP))
}

// ------------------------------------------------------------- diff_impact

/// Files listed per changed symbol, and lines per file, by default: an
/// agent's context is smaller than a terminal's scrollback.
const MCP_IMPACT_FILES: usize = 50;
const MCP_IMPACT_LINES: usize = 2;

#[derive(serde::Deserialize)]
struct DiffImpactArgs {
    diff: String,
    root: Option<String>,
    max_files: Option<usize>,
    max_lines: Option<usize>,
}

async fn diff_impact(state: &WebState, a: DiffImpactArgs) -> ToolResult {
    let req = super::graph::DiffImpactRequest {
        diff: a.diff,
        root: a.root,
        max_files: Some(a.max_files.unwrap_or(MCP_IMPACT_FILES)),
        max_lines: Some(a.max_lines.unwrap_or(MCP_IMPACT_LINES)),
    };
    let Json(report) = graph::diff_impact_handler(State(state.clone()), Json(req)).await?;
    let mut out = crate::impact::report::summary(&report);
    out.push_str(".\n");
    out.push_str(&crate::impact::report::grouped(
        &report,
        &|p| p.to_string(),
        false,
    ));
    Ok(out)
}

// ------------------------------------------------------------- import_path

#[derive(serde::Deserialize)]
struct PathArgs {
    from: String,
    to: String,
}

async fn import_path(state: &WebState, a: PathArgs) -> ToolResult {
    let q = query(json!({ "from": a.from, "to": a.to }))?;
    let Json(resp) = graph::path_handler(State(state.clone()), q).await?;
    Ok(tool_text::import_path(&reshape(&resp)?))
}

// ------------------------------------------------------ dependency_overview

#[derive(serde::Deserialize)]
struct OverviewArgs {
    #[serde(default)]
    directory: String,
    limit: Option<usize>,
}

async fn dependency_overview(state: &WebState, a: OverviewArgs) -> ToolResult {
    let n = limit(a.limit, 30, 200);
    let dir = tool_text::overview_dir(&a.directory);
    let Json(modules) = graph::modules_handler(State(state.clone()), query(json!({}))?).await?;
    let q = query(json!({ "q": dir, "limit": n.min(tool_text::OVERVIEW_HUB_FILES) }))?;
    let Json(files) = graph::files_handler(State(state.clone()), q).await?;
    Ok(tool_text::dependency_overview(
        &reshape(&modules)?,
        &reshape(&files)?,
        &dir,
        n,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(origin: Option<&str>, host: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::HOST, host.parse().unwrap());
        if let Some(o) = origin {
            h.insert(header::ORIGIN, o.parse().unwrap());
        }
        h
    }

    #[test]
    fn origin_check_allows_local_and_listed_origins_only() {
        let none: Vec<String> = vec![];
        assert!(origin_allowed(&headers(None, "127.0.0.1:8080"), &none));
        assert!(origin_allowed(
            &headers(Some("http://localhost:3000"), "127.0.0.1:8080"),
            &none
        ));
        assert!(origin_allowed(
            &headers(Some("http://127.0.0.1:8080"), "127.0.0.1:8080"),
            &none
        ));
        assert!(origin_allowed(
            &headers(Some("http://[::1]:5173"), "[::1]:8080"),
            &none
        ));
        assert!(origin_allowed(
            &headers(Some("https://code.example"), "code.example"),
            &none
        ));
        assert!(!origin_allowed(
            &headers(Some("https://evil.example"), "127.0.0.1:8080"),
            &none
        ));
        assert!(!origin_allowed(
            &headers(Some("http://localhost.evil.example"), "127.0.0.1:8080"),
            &none
        ));
        let listed = vec!["https://ide.example".to_string()];
        assert!(origin_allowed(
            &headers(Some("https://ide.example"), "127.0.0.1:8080"),
            &listed
        ));
    }
}
