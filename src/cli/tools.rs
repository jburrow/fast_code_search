//! `fcs read`, `fcs graph …` and `fcs status PATH…`: the MCP tools that are
//! not searches, on the command line.
//!
//! Each one asks the server's REST API and renders the answer with
//! [`crate::web::tool_text`], the same code the MCP tools use, so an agent
//! driving `fcs` reads the same text an MCP client gets. `--json` prints the
//! REST response instead. These need the server: the on-disk index has no
//! fallback for them.

use super::format::Format;
use super::Session;
use crate::web::tool_text::{self, CLI};
use anyhow::{anyhow, bail, Context, Result};
use clap::{Args, Subcommand};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::time::Duration;

/// `fcs read`.
#[derive(Args, Debug, Clone)]
pub struct ReadArgs {
    /// The file, as search results print it (a unique suffix such as
    /// src/main.rs also works). `PATH:N` (or a hit's `PATH:N:COL`) starts
    /// at line N and `PATH:N-M` reads lines N to M.
    #[arg(value_name = "PATH")]
    pub path: String,
    /// First line to print (default 1)
    #[arg(long, value_name = "N")]
    pub start: Option<usize>,
    /// Last line to print, inclusive (default: the end of the file)
    #[arg(long, value_name = "N", conflicts_with = "lines")]
    pub end: Option<usize>,
    /// Lines to print from the start line
    #[arg(short = 'n', long, value_name = "N")]
    pub lines: Option<usize>,
}

/// `fcs graph`.
#[derive(Subcommand, Debug, Clone)]
pub enum GraphCommand {
    /// The files a file imports and the files that import it, with the line
    /// of each direct import (MCP file_dependencies)
    Deps(DepsArgs),
    /// Every file that directly or transitively imports any of these files,
    /// nearest first, tests apart (MCP change_impact)
    Affected(AffectedArgs),
    /// The shortest chain of imports between two files (MCP import_path)
    Path(PathArgs),
    /// The most connected folders, folder imports, import cycles and hub
    /// files (MCP dependency_overview)
    Overview(OverviewArgs),
}

#[derive(Args, Debug, Clone)]
pub struct DepsArgs {
    #[arg(value_name = "PATH")]
    pub path: String,
    /// out = what it imports, in = what imports it
    #[arg(long, default_value = "both", value_parser = ["in", "out", "both"])]
    pub direction: String,
    /// Import hops to follow (1 to 4)
    #[arg(long, default_value_t = 1, value_name = "N", value_parser = clap::value_parser!(u8).range(1..=4))]
    pub depth: u8,
    /// Files listed per hop; the rest are counted (at most the server's
    /// `[mcp] graph_max_limit`)
    #[arg(long, value_name = "N", default_value_t = crate::config::McpConfig::default().graph_default_limit)]
    pub limit: usize,
}

#[derive(Args, Debug, Clone)]
pub struct AffectedArgs {
    #[arg(value_name = "PATH", required = true)]
    pub paths: Vec<String>,
    /// Files listed in each group (tests, code); the rest are counted
    /// (default and maximum: the server's `[mcp] graph_default_limit` and
    /// `graph_max_limit`)
    #[arg(long, value_name = "N")]
    pub limit: Option<usize>,
}

#[derive(Args, Debug, Clone)]
pub struct PathArgs {
    #[arg(value_name = "FROM")]
    pub from: String,
    #[arg(value_name = "TO")]
    pub to: String,
}

#[derive(Args, Debug, Clone)]
pub struct OverviewArgs {
    /// Only folders whose path contains this, e.g. src/search
    #[arg(value_name = "DIR", default_value = "")]
    pub directory: String,
    /// Folders and folder imports listed
    #[arg(long, value_name = "N", default_value_t = 30, value_parser = clap::value_parser!(u16).range(1..=200))]
    pub limit: u16,
}

impl Session {
    /// GET `path` from the server with `params` and decode the JSON body,
    /// retrying briefly while the index is being updated (503).
    pub(super) fn get_json<T: DeserializeOwned>(
        &self,
        path: &str,
        params: &[(&str, String)],
    ) -> Result<T> {
        if self.conn.offline {
            bail!(
                "this command needs the server: the on-disk index has no fallback for it (drop --offline)"
            );
        }
        let url = format!("{}{path}", self.server);
        let mut attempt = 0;
        let mut fallback_client: Option<reqwest::blocking::Client> = None;
        loop {
            attempt += 1;
            let (status_code, status_display, retry_after, body) =
                if let Some(client) = &fallback_client {
                    let resp = match client.get(&url).query(params).send() {
                        Ok(r) => r,
                        Err(e) if e.is_connect() => {
                            return Err(anyhow!(
                                "cannot reach the search server at {} ({e}).\n  \
                                 Start it, or point at another with --server URL or $FCS_SERVER.",
                                self.server
                            ))
                        }
                        Err(e) => bail!("request failed: {e}"),
                    };
                    let status = resp.status();
                    let retry_after = resp
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.parse::<u64>().ok());
                    let body = resp.text().context("reading response")?;
                    (status.as_u16(), status.to_string(), retry_after, body)
                } else {
                    match super::plain_http::get(
                        &self.server,
                        path,
                        params,
                        super::TOKEN_ENV,
                        Duration::from_secs(2),
                        Duration::from_secs(35),
                    ) {
                        super::plain_http::PlainGetOutcome::Response {
                            status,
                            retry_after,
                            body,
                        } => {
                            let disp = reqwest::StatusCode::from_u16(status)
                                .map(|s| s.to_string())
                                .unwrap_or_else(|_| status.to_string());
                            (status, disp, retry_after, body)
                        }
                        super::plain_http::PlainGetOutcome::Unreachable(e) => {
                            return Err(anyhow!(
                                "cannot reach the search server at {} ({e}).\n  \
                                 Start it, or point at another with --server URL or $FCS_SERVER.",
                                self.server
                            ));
                        }
                        super::plain_http::PlainGetOutcome::TimedOut(e) => {
                            bail!("request failed: {e}");
                        }
                        super::plain_http::PlainGetOutcome::Failed(e) => return Err(e),
                        super::plain_http::PlainGetOutcome::Fallback => {
                            fallback_client = Some(self.client(0)?);
                            attempt -= 1;
                            continue;
                        }
                    }
                };
            if status_code == 503 && attempt < 3 {
                let wait = retry_after.unwrap_or(1);
                std::thread::sleep(Duration::from_secs(wait.min(5)));
                continue;
            }
            if !(200..300).contains(&status_code) {
                let msg = serde_json::from_str::<crate::web::ErrorResponse>(&body)
                    .map(|e| e.error)
                    .unwrap_or_else(|_| body.trim().to_string());
                if status_code == 404 && msg.is_empty() {
                    bail!(
                        "the server at {} has no {path} (older than this fcs; restart it with this version)",
                        self.server
                    );
                }
                if msg.is_empty() {
                    bail!("server answered {status_display}");
                }
                bail!("{msg}");
            }
            return serde_json::from_str(&body)
                .map_err(|e| anyhow!("unexpected response from {url}: {e}"));
        }
    }

    fn json_out(&self) -> bool {
        self.format == Format::Json
    }
}

fn pretty(v: &Value) -> Result<String> {
    Ok(serde_json::to_string_pretty(v)? + "\n")
}

/// `PATH:N` or `PATH:N-M` → (PATH, N, M). A Windows drive letter or a
/// colon in a file name is left alone unless digits follow the last colon.
pub fn split_line_suffix(arg: &str) -> (&str, Option<usize>, Option<usize>) {
    let Some((path, tail)) = arg.rsplit_once(':') else {
        return (arg, None, None);
    };
    if path.is_empty() {
        return (arg, None, None);
    }
    let (a, b) = match tail.split_once('-') {
        Some((a, b)) => (a, Some(b)),
        None => (tail, None),
    };
    let Ok(start) = a.parse::<usize>() else {
        return (arg, None, None);
    };
    match b.map(str::parse::<usize>) {
        // `path:line:column`, as search results print a hit.
        None => match path.rsplit_once(':') {
            Some((p, line)) if !p.is_empty() && line.parse::<usize>().is_ok() => {
                (p, line.parse().ok(), None)
            }
            _ => (path, Some(start), None),
        },
        Some(Ok(end)) => (path, Some(start), Some(end)),
        Some(Err(_)) => (arg, None, None),
    }
}

/// `fcs read`.
pub fn read(session: &Session, args: &ReadArgs) -> Result<(String, i32)> {
    let (path, from_start, from_end) = split_line_suffix(&args.path);
    // A whole-path match first: a file may really be named `a:3`.
    let (file, start, end) =
        match session.get_json::<Value>("/api/file", &[("file", args.path.clone())]) {
            Ok(f) => (f, args.start, args.end),
            Err(_) if from_start.is_some() => (
                session.get_json::<Value>("/api/file", &[("file", path.to_string())])?,
                args.start.or(from_start),
                args.end.or(from_end),
            ),
            Err(e) => return Err(e),
        };
    if session.json_out() {
        return Ok((pretty(&file)?, 0));
    }
    let parsed: tool_text::FileJson =
        serde_json::from_value(file).context("unexpected /api/file response")?;
    let end = match (end, args.lines) {
        (Some(e), _) => Some(e),
        (None, Some(n)) => Some(start.unwrap_or(1).max(1) + n.max(1) - 1),
        (None, None) => None,
    };
    let text = tool_text::read_file(&parsed, start, end, usize::MAX, usize::MAX, CLI)
        .map_err(|e| anyhow!(e))?;
    Ok((text, 0))
}

/// Joins an imports-side and an importers-side neighbourhood: the second
/// one's file (depth 0) is dropped, its other nodes, hidden levels and edges
/// added, and `downstream` taken from it.
fn merge_sides(mut first: Value, second: Value) -> Value {
    for key in ["nodes", "hidden", "edges"] {
        let (Some(into), Some(from)) = (
            first.get_mut(key).and_then(Value::as_array_mut),
            second.get(key).and_then(Value::as_array),
        ) else {
            continue;
        };
        for item in from {
            let root = key == "nodes" && item["depth"].as_i64() == Some(0);
            if !root && !into.contains(item) {
                into.push(item.clone());
            }
        }
    }
    first["downstream"] = second["downstream"].clone();
    first
}

/// `fcs graph …`.
pub fn graph(session: &Session, cmd: &GraphCommand) -> Result<(String, i32)> {
    match cmd {
        GraphCommand::Deps(a) => {
            let sides = tool_text::Sides::parse(&a.direction).map_err(|e| anyhow!(e))?;
            let depth = usize::from(a.depth);
            // One walk per side: a file in an import cycle is both an import
            // and an importer, and the both-sides neighbourhood would show it
            // on one side only.
            let mut set: Option<Value> = None;
            for (wanted, side) in [
                (sides.imports(), "imports"),
                (sides.imported_by(), "imported_by"),
            ] {
                if !wanted {
                    continue;
                }
                let part: Value = session.get_json(
                    "/api/graph/neighborhood",
                    &[
                        ("file", a.path.clone()),
                        ("depth", depth.to_string()),
                        ("limit", a.limit.to_string()),
                        ("side", side.to_string()),
                    ],
                )?;
                set = Some(match set {
                    None => part,
                    Some(first) => merge_sides(first, part),
                });
            }
            let mut set = set.expect("Sides covers at least one side");
            let file = set["file"].as_str().unwrap_or(&a.path).to_string();
            let imports: Option<Value> = if sides.imports() {
                session
                    .get_json("/api/graph/imports", &[("file", file)])
                    .ok()
            } else {
                None
            };
            if session.json_out() {
                if let Some(i) = &imports {
                    set["imports"] = i["imports"].clone();
                }
                return Ok((pretty(&set)?, 0));
            }
            let parsed: tool_text::NeighborhoodJson =
                serde_json::from_value(set).context("unexpected neighborhood response")?;
            let imports: Option<tool_text::ImportsJson> =
                imports.and_then(|i| serde_json::from_value(i).ok());
            Ok((
                tool_text::file_dependencies(&parsed, imports.as_ref(), depth, sides),
                0,
            ))
        }
        GraphCommand::Affected(a) => {
            let mut params = vec![("files", a.paths.join(";"))];
            if let Some(n) = a.limit {
                params.push(("limit", n.to_string()));
            }
            let v: Value = session.get_json("/api/graph/change-impact", &params)?;
            if session.json_out() {
                return Ok((pretty(&v)?, 0));
            }
            let r: crate::web::ChangeImpactResponse =
                serde_json::from_value(v).context("unexpected change-impact response")?;
            let code = i32::from(r.affected == 0);
            Ok((tool_text::change_impact(&r, CLI), code))
        }
        GraphCommand::Path(a) => {
            let v: Value = session.get_json(
                "/api/graph/path",
                &[("from", a.from.clone()), ("to", a.to.clone())],
            )?;
            if session.json_out() {
                return Ok((pretty(&v)?, 0));
            }
            let p: tool_text::PathJson =
                serde_json::from_value(v).context("unexpected path response")?;
            let code = i32::from(!p.found);
            Ok((tool_text::import_path(&p), code))
        }
        GraphCommand::Overview(a) => {
            let n = usize::from(a.limit);
            let dir = tool_text::overview_dir(&a.directory);
            let modules: Value = session.get_json("/api/graph/modules", &[])?;
            let hubs: Value = session.get_json(
                "/api/graph/files",
                &[
                    ("q", dir.clone()),
                    ("limit", n.min(tool_text::OVERVIEW_HUB_FILES).to_string()),
                ],
            )?;
            if session.json_out() {
                return Ok((
                    pretty(&serde_json::json!({"modules": modules, "hub_files": hubs}))?,
                    0,
                ));
            }
            let modules: tool_text::ModulesJson =
                serde_json::from_value(modules).context("unexpected modules response")?;
            let hubs: tool_text::GraphFilesJson =
                serde_json::from_value(hubs).context("unexpected files response")?;
            Ok((tool_text::dependency_overview(&modules, &hubs, &dir, n), 0))
        }
    }
}

/// `fcs branches`.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct BranchesArgs {
    /// A glob over branch names (`release-*`), or text a name contains
    #[arg(value_name = "PATTERN")]
    pub pattern: Option<String>,
    /// Branches to list
    #[arg(short = 'n', long = "limit", default_value_t = crate::web::DEFAULT_BRANCH_PAGE, value_name = "N")]
    pub limit: usize,
    /// Skip this many branches (the output says the next offset)
    #[arg(long, default_value_t = 0, value_name = "N")]
    pub offset: usize,
}

/// `fcs branches [PATTERN]`: the branches of a branch layout.
pub fn branches(session: &Session, a: &BranchesArgs) -> Result<(String, i32)> {
    let pattern = a.pattern.clone().unwrap_or_default();
    let v: Value = session.get_json(
        "/api/branches",
        &[
            ("q", pattern.clone()),
            (
                "limit",
                a.limit.min(crate::web::MAX_BRANCH_PAGE).to_string(),
            ),
            ("offset", a.offset.to_string()),
        ],
    )?;
    if session.json_out() {
        return Ok((pretty(&v)?, 0));
    }
    let r: crate::web::BranchesResponse =
        serde_json::from_value(v).context("unexpected /api/branches response")?;
    Ok((tool_text::branches(&r, &pattern, CLI), 0))
}

/// `fcs status PATH…`: whether each file is indexed and current.
pub fn path_status(session: &Session, paths: &[String]) -> Result<String> {
    if paths.len() > crate::web::MAX_STATUS_PATHS {
        bail!("at most {} paths per call", crate::web::MAX_STATUS_PATHS);
    }
    let v: Value = session.get_json("/api/status", &[("paths", paths.join(";"))])?;
    if session.json_out() {
        return pretty(&v);
    }
    let st: crate::web::StatusResponse =
        serde_json::from_value(v).context("unexpected /api/status response")?;
    Ok(tool_text::index_status(
        &st,
        crate::search::unix_now_ms(),
        CLI,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_suffixes_split_only_when_numeric() {
        assert_eq!(split_line_suffix("r/a.rs:12"), ("r/a.rs", Some(12), None));
        assert_eq!(
            split_line_suffix("r/a.rs:12-40"),
            ("r/a.rs", Some(12), Some(40))
        );
        assert_eq!(split_line_suffix("r/a.rs:12:5"), ("r/a.rs", Some(12), None));
        assert_eq!(split_line_suffix("r/a.rs"), ("r/a.rs", None, None));
        assert_eq!(split_line_suffix(r"C:\r\a.rs"), (r"C:\r\a.rs", None, None));
        assert_eq!(split_line_suffix("r/a:b.rs"), ("r/a:b.rs", None, None));
        assert_eq!(split_line_suffix("r/a.rs:1-x"), ("r/a.rs:1-x", None, None));
        assert_eq!(split_line_suffix(":3"), (":3", None, None));
    }
}
