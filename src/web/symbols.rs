//! `/api/symbols` and `/api/outline`: what an editor needs to offer symbol
//! search and a file outline from fcs (VS Code's `WorkspaceSymbolProvider`
//! and `DocumentSymbolProvider`, LSP `workspace/symbol` and
//! `textDocument/documentSymbol`).
//!
//! Positions come both ways editors use: `line` 1-based as search results
//! give it, and LSP ranges (`range`, `selection_range`) with 0-based lines
//! and UTF-16 `character`s, which go straight into a `vscode.Range`.

use super::api::{try_read_engine, ApiError, ApiQuery};
use super::WebState;
use crate::search::{FoundSymbol, SymbolQuery};
use crate::symbols::{Symbol, SymbolExtractor, SymbolType};
use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};

/// Query parameters of `/api/symbols`.
#[derive(Debug, Deserialize)]
pub struct SymbolsQuery {
    /// The name, or part of it (empty: no results).
    #[serde(default)]
    q: String,
    /// Page size (0 or absent = `search.default_page_size`; capped at
    /// `search.max_page_size`).
    #[serde(default)]
    max: usize,
    /// Definitions to skip before the page.
    #[serde(default)]
    offset: usize,
    /// Compare case exactly.
    #[serde(default)]
    case: bool,
    /// Also match names holding the query's letters in order
    /// (`srchEng` finds `SearchEngine`), ranked after names holding it whole.
    #[serde(default)]
    fuzzy: bool,
    /// Comma-separated kinds to keep (`function,method`).
    #[serde(default)]
    kind: String,
    /// Semicolon-separated globs a path must match / must not match.
    #[serde(default)]
    include: String,
    #[serde(default)]
    exclude: String,
}

/// An LSP position: 0-based line, UTF-16 code units into it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct LspPosition {
    pub line: usize,
    pub character: usize,
}

/// An LSP range, end exclusive.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct LspRange {
    pub start: LspPosition,
    pub end: LspPosition,
}

/// One definition found by name.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolJson {
    pub name: String,
    /// `function`, `method`, `class`, `struct`, `enum`, `interface`,
    /// `trait`, `type`, `module`, `macro`, `field`, `property`, `constant`
    /// or `variable`.
    pub kind: String,
    /// LSP `SymbolKind` (VS Code's is this minus one).
    pub lsp_kind: u8,
    /// The definitions it sits inside, outermost first, joined with `.`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    /// The path as search results show it (what `/api/file` takes).
    pub file_path: String,
    /// 1-based, as search results give it.
    pub line: usize,
    /// 0-based character column of the name, as `match_column` in search
    /// results.
    pub column: usize,
    /// The name, in LSP terms (VS Code's `selectionRange`). The whole
    /// declaration is `/api/outline`'s.
    pub selection_range: LspRange,
    /// False when the file changed since it was indexed and the name is no
    /// longer on its line: the position is where it was.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
    pub score: f64,
}

/// `/api/symbols`'s answer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolsResponse {
    pub query: String,
    pub symbols: Vec<SymbolJson>,
    /// Every matching definition, on every page.
    pub total: usize,
    pub offset: usize,
    /// The `offset` of the next page, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    /// The index was still being built: files not indexed yet could not
    /// match, so `total` counts only what is indexed so far.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub indexing: bool,
    pub elapsed_ms: f64,
}

impl From<FoundSymbol> for SymbolJson {
    fn from(s: FoundSymbol) -> Self {
        Self {
            kind: s.kind.as_str().to_string(),
            lsp_kind: s.kind.lsp_kind(),
            container: s.container,
            file_path: s.file_path,
            line: s.line + 1,
            column: s.column,
            selection_range: LspRange {
                start: LspPosition {
                    line: s.line,
                    character: s.column_utf16,
                },
                end: LspPosition {
                    line: s.line,
                    character: s.end_column_utf16,
                },
            },
            stale: !s.position_current,
            score: s.score,
            name: s.name,
        }
    }
}

fn parse_kinds(kinds: &str) -> Result<Vec<SymbolType>, String> {
    kinds
        .split(',')
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(|k| {
            SymbolType::parse(k)
                .filter(|&t| t != SymbolType::FileName)
                .ok_or_else(|| {
                    format!(
                        "Unknown kind {k:?}: use function, method, class, struct, enum, interface, \
                         trait, type, module, macro, field, property, constant or variable"
                    )
                })
        })
        .collect()
}

fn join_error(e: tokio::task::JoinError) -> ApiError {
    ApiError::from((
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("Task join error: {e}"),
    ))
}

/// Definitions whose name matches `q`, best first, one per definition.
pub async fn symbols_handler(
    State(state): State<WebState>,
    ApiQuery(params): ApiQuery<SymbolsQuery>,
) -> Result<Json<SymbolsResponse>, ApiError> {
    let bad = |e: String| ApiError::from((StatusCode::BAD_REQUEST, e));
    let settings = state.search_settings;
    settings.check_offset(params.offset).map_err(bad)?;
    let query = SymbolQuery {
        text: params.q.clone(),
        case_sensitive: params.case,
        fuzzy: params.fuzzy,
        kinds: parse_kinds(&params.kind).map_err(bad)?,
        include: params.include,
        exclude: params.exclude,
        offset: params.offset,
        limit: settings.page_size(params.max),
    };
    let permit = state
        .search_permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| {
            state.metrics.record_rejected();
            ApiError::from((
                StatusCode::SERVICE_UNAVAILABLE,
                "Too many concurrent searches, please try again shortly".to_string(),
            ))
        })?;
    let engine = state.engine.clone();
    tokio::task::spawn_blocking(move || -> Result<_, ApiError> {
        let _permit = permit;
        let start = std::time::Instant::now();
        let engine = try_read_engine(&engine)?;
        let found = engine
            .find_symbols(&query)
            .map_err(|e| ApiError::from((StatusCode::BAD_REQUEST, format!("{e:#}"))))?;
        let end = query.offset + found.symbols.len();
        Ok(Json(SymbolsResponse {
            query: query.text,
            next_offset: (end < found.total).then_some(end),
            total: found.total,
            offset: query.offset,
            indexing: found.indexing,
            symbols: found.symbols.into_iter().map(SymbolJson::from).collect(),
            elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
        }))
    })
    .await
    .map_err(join_error)?
}

/// `/api/outline` as a GET: an indexed file, as it is on disk.
#[derive(Debug, Deserialize)]
pub struct OutlineQuery {
    /// The file, as search results show it (a unique suffix also works).
    file: String,
}

/// `/api/outline` as a POST: any file's text, such as an editor's unsaved
/// buffer. The path picks the language and need not be indexed.
#[derive(Debug, Deserialize)]
pub struct OutlineBody {
    file: String,
    content: String,
}

/// One definition of a file, with the ones inside it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutlineSymbol {
    pub name: String,
    pub kind: String,
    pub lsp_kind: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    /// 1-based line of the name.
    pub line: usize,
    /// The whole declaration (decorators, attributes in its node and
    /// `export` included), in LSP terms.
    pub range: LspRange,
    /// The name.
    pub selection_range: LspRange,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<OutlineSymbol>,
}

/// `/api/outline`'s answer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutlineResponse {
    pub file: String,
    /// Whether fcs parses this kind of file at all; when false `symbols` is
    /// empty because the language is not supported, not because the file
    /// defines nothing.
    pub supported: bool,
    /// Top-level definitions, in source order.
    pub symbols: Vec<OutlineSymbol>,
    /// Every definition, at every depth.
    pub total: usize,
}

/// Where each line starts, to turn byte columns into UTF-16 ones.
struct Lines<'a> {
    text: &'a str,
    starts: Vec<usize>,
}

impl<'a> Lines<'a> {
    fn new(text: &'a str) -> Self {
        let mut starts = vec![0];
        starts.extend(memchr::memchr_iter(b'\n', text.as_bytes()).map(|i| i + 1));
        Self { text, starts }
    }

    fn position(&self, line: usize, byte_column: usize) -> LspPosition {
        let start = self.starts.get(line).copied().unwrap_or(self.text.len());
        let end = (start + byte_column).min(self.text.len());
        let character = self
            .text
            .get(start..end)
            .map_or(byte_column, |s| s.encode_utf16().count());
        LspPosition { line, character }
    }
}

/// The outline of `content`, as `file`'s language parses it.
pub fn outline(file: &str, content: &str) -> OutlineResponse {
    let extractor = SymbolExtractor::new_for_source(std::path::Path::new(file), Some(content));
    let supported = extractor.is_supported();
    let symbols: Vec<Symbol> = extractor.outline(content).unwrap_or_default();
    let lines = Lines::new(content);
    let parents = crate::symbols::parents(&symbols);
    let mut nodes: Vec<Option<OutlineSymbol>> = symbols
        .iter()
        .map(|s| {
            let name_start = lines.position(s.line, s.column);
            let name_end = lines.position(s.line, s.column + s.name.len());
            let selection_range = LspRange {
                start: name_start,
                end: name_end,
            };
            let range = s.span.map_or(selection_range, |p| LspRange {
                start: lines.position(p.start_line, p.start_column),
                end: lines.position(p.end_line, p.end_column),
            });
            Some(OutlineSymbol {
                name: s.name.clone(),
                kind: s.symbol_type.as_str().to_string(),
                lsp_kind: s.symbol_type.lsp_kind(),
                container: s.container.clone(),
                line: s.line + 1,
                range,
                selection_range,
                children: Vec::new(),
            })
        })
        .collect();
    // Children before parents: a parent's span starts at or before its
    // children's and, starting at the same place, ends later.
    let mut order: Vec<usize> = (0..nodes.len()).collect();
    order.sort_by_key(|&i| {
        let r = nodes[i].as_ref().unwrap().range;
        std::cmp::Reverse((
            (r.start.line, r.start.character),
            std::cmp::Reverse((r.end.line, r.end.character)),
            i,
        ))
    });
    let mut roots = Vec::new();
    for i in order {
        let node = nodes[i].take().unwrap();
        match parents[i].and_then(|p| nodes[p].as_mut()) {
            Some(parent) => parent.children.push(node),
            None => roots.push(node),
        }
    }
    fn sort(list: &mut [OutlineSymbol]) {
        list.sort_by_key(|n| (n.range.start.line, n.range.start.character));
        for n in list {
            sort(&mut n.children);
        }
    }
    sort(&mut roots);
    OutlineResponse {
        file: file.to_string(),
        supported,
        total: symbols.len(),
        symbols: roots,
    }
}

/// The outline of an indexed file as it is on disk.
pub async fn outline_handler(
    State(state): State<WebState>,
    ApiQuery(params): ApiQuery<OutlineQuery>,
) -> Result<Json<OutlineResponse>, ApiError> {
    let engine = state.engine.clone();
    tokio::task::spawn_blocking(move || -> Result<_, ApiError> {
        let (path, content) = {
            let engine = try_read_engine(&engine)?;
            let not_found = || {
                ApiError::from((
                    StatusCode::NOT_FOUND,
                    format!("File not found: {}", params.file),
                ))
            };
            let id = engine.find_file_id(&params.file).ok_or_else(not_found)?;
            let file = engine.file_store.get(id).ok_or_else(not_found)?;
            let content = file
                .as_str()
                .map_err(|e| {
                    ApiError::from((
                        StatusCode::UNPROCESSABLE_ENTITY,
                        format!("File is not valid UTF-8: {e}"),
                    ))
                })?
                .to_string();
            (engine.make_display_path(&file.path), content)
        };
        // Parsed with the engine unlocked.
        Ok(Json(outline(&path, &content)))
    })
    .await
    .map_err(join_error)?
}

/// The outline of text the caller sends (an editor's unsaved buffer).
pub async fn outline_post_handler(
    Json(body): Json<OutlineBody>,
) -> Result<Json<OutlineResponse>, ApiError> {
    tokio::task::spawn_blocking(move || Json(outline(&body.file, &body.content)))
        .await
        .map_err(join_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outline_nests_with_ranges_in_utf16() {
        let src =
            "// é😀\nclass Model:\n    def save(self):\n        pass\n\ndef top():\n    pass\n";
        let out = outline("m.py", src);
        assert!(out.supported);
        assert_eq!(out.total, 3);
        let names: Vec<_> = out.symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["Model", "top"]);
        let model = &out.symbols[0];
        assert_eq!(model.kind, "class");
        assert_eq!(model.lsp_kind, 5);
        assert_eq!(
            model.range.start,
            LspPosition {
                line: 1,
                character: 0
            }
        );
        assert_eq!(
            model.range.end,
            LspPosition {
                line: 3,
                character: 12
            }
        );
        assert_eq!(
            model.selection_range.start,
            LspPosition {
                line: 1,
                character: 6
            }
        );
        assert_eq!(
            model.selection_range.end,
            LspPosition {
                line: 1,
                character: 11
            }
        );
        let save = &model.children[0];
        assert_eq!((save.name.as_str(), save.kind.as_str()), ("save", "method"));
        assert_eq!(save.container.as_deref(), Some("Model"));
        assert_eq!(save.line, 3);
    }

    #[test]
    fn utf16_columns_count_surrogate_pairs() {
        let lines = Lines::new("a😀b\nx");
        // 'a' (1) + '😀' (2 UTF-16 units) before 'b' at byte 5.
        assert_eq!(lines.position(0, 5).character, 3);
        assert_eq!(lines.position(1, 1).character, 1);
    }

    #[test]
    fn unsupported_files_say_so() {
        let out = outline("notes.txt", "hello");
        assert!(!out.supported);
        assert!(out.symbols.is_empty());
    }

    #[test]
    fn kinds_parse_and_reject_unknown_ones() {
        assert_eq!(
            parse_kinds("function, method").unwrap(),
            [SymbolType::Function, SymbolType::Method]
        );
        assert!(parse_kinds("file_name").is_err());
        assert!(parse_kinds("widget").is_err());
        assert!(parse_kinds("").unwrap().is_empty());
    }
}
