# API and configuration reference

Everything the server exposes: the REST API served on `web_address`
(default `127.0.0.1:8080`), the gRPC service on `address` (default
`127.0.0.1:50051`, or on `web_address` too with `single_port = true`), the
server's command line, and the configuration file.
The web UI's own `/docs.html` page carries the same REST reference with
live examples.

## REST API

Errors are JSON (`{"error": "…"}`) with the right status: 400 for bad
parameters or an invalid regex, 404 for an unknown file, 503 with
`Retry-After` while the index is being written, 504 with the same envelope
when the request timeout is hit.

| Endpoint | Description |
|----------|-------------|
| `GET /api/search` | Search (text, regex, symbols, references) |
| `GET /api/file?file=…` | Full content of an indexed file |
| `GET /api/context?file=…&line=N&context=K` | Lines around a match (K ≤ 200) |
| `GET /api/symbols?q=…` | Definitions by name, one row each, with kind, container and the name's LSP range: for an editor's workspace symbol search. See [Symbols for editors](#symbols-for-editors) |
| `GET /api/outline?file=…` / `POST /api/outline` | A file's definitions as a tree, each with its whole declaration's range and its name's: for an editor's outline |
| `GET /api/dependents?file=…` / `GET /api/dependencies?file=…` | Files that import this file / files it imports |
| `POST /api/impact` | The files that use each symbol a diff changes. See [Diff impact](#post-apiimpact) |
| `POST /mcp` | Model Context Protocol for coding agents. See [MCP](#mcp-coding-agents) |
| `GET /api/graph/…` | The import graph: neighbourhoods, impact, import chains, the folder map. See [Import graph](#import-graph) |
| `GET /api/branches?q=…` | Branch folders by name, with their file counts (`q`: a glob, or text a name contains; `offset`, `limit` up to 1,000). Empty without a [branch layout](book/src/guides/branches.md) |
| `GET /api/stats` | Index statistics (files, trigrams, dependency edges, content bytes), `folders` (the names of the configured folders) and `index` (see [Index freshness](#index-freshness)) |
| `GET /api/status` | Indexing progress, and how current the index is (see [Index freshness](#index-freshness)) |
| `GET /api/health` | Liveness (`{"status":"healthy","version":…,"problems":N}`); `problems` counts startup and storage problems |
| `GET /api/ready` | Readiness: 200 once there is an index to search, 503 otherwise |
| `GET /api/diagnostics` | Index health, extension breakdown, self-tests, and `service`: web UI and gRPC status, where the index is saved, and the problems (a problem marks the status `degraded`) |
| `GET /api/check` | Check the live index against itself and the disk: invariant violations, content and discovery differences, and the background scrub's findings, as counts with example paths; `skipped` counts the files left out of the index by reason (`binary`, `too_large`, `not_utf8`, `excluded`, `other_extension`) and extension. Parameters `content` (files to read, default 2000), `all`, `discovery` (default true), `examples` (default 5). One at a time (429 while one runs). See the book's "Checking a live index" |
| `GET /metrics` | Prometheus text format (request counters, latency histogram, index gauges) |
| `WS /ws/progress` | Live indexing progress frames |

### `GET /api/search`

| Parameter | Default | Description |
|-----------|---------|-------------|
| `q` | required | Query. Plain text understands the [query syntax](#query-syntax); with `regex=true` it is a regular expression. |
| `max` | 50 | Page size, 1 to `search.max_page_size` (1,000) (`0` = `search.default_page_size`). |
| `offset` | 0 | Hits to skip; ordering is deterministic, so `offset=max` is page two. At most `search.max_page_offset` (100,000 by default). |
| `regex` | false | Treat `q` as a regex (Rust `regex` syntax, matched one line at a time unless the pattern mentions `\n` or sets `(?s)`). |
| `symbols` | false | Definitions only (functions, types, classes, …) plus filename matches. |
| `references` | false | Uses of the identifier in `q`: call sites and type mentions. Cannot be combined with `regex` or `symbols` (400). |
| `case` | — | `true` / `false` overrides `case:` in the query. Plain text ignores case by default; a regex is case-sensitive by default and `case=false` adds `(?i)`. |
| `word` | — | `true` for whole-word matching. |
| `include` / `exclude` | — | Semicolon-separated path globs (`src/**/*.rs;lib/**`). |
| `branch` / `changed` | — | Semicolon-separated branch names or globs, as `branch:` / `changed:` in the query; they apply in regex mode too. See [Branch folders](book/src/guides/branches.md). |
| `rank` | auto | Deprecated: every search is ranked the same way, reading candidate files best first (by a per-file score that needs no reads) until the match budget is spent. The only difference left is that `full` ignores `max_files`; with the default (no file limit) all three values give the same results. The web UI and MCP no longer offer it. |
| `max_files` | `search.fast_rank_files` (no limit) | Most candidate files a search reads. Capped by `search.max_fast_rank_files`, reported in `max_files_allowed` when the server sets one. When `candidates_searched` < `total_candidates`, ask again with `max_files=total_candidates` to search the rest. |
| `context` | 0 | Context lines before and after each hit, 0 to `search.max_context_lines` (10). |
| `timeout_ms` | 0 | Stop scanning after this long and return the best hits so far (capped at `search.max_timeout_secs`, 30 s; every search also runs under the server's request timeout). |
| `files` | 0 | Also return up to this many files whose *path* matches `q`, 0 to `search.max_path_matches` (100), in `files` (first page of a text or regex search only). |
| `hit_files` | 0 | Also return the first this-many files with hits, in rank order with their hit counts, in `hit_files`. There is no other cap, so a very large number returns them all. |

Response:

```json
{
  "results": [{
    "file_path": "proj/src/main.rs",
    "line_number": 5,
    "content": "fn helper_target(x: i32) -> i32 {",
    "match_start": 3, "match_end": 16,
    "line_match_start": 3, "line_match_end": 16, "match_column": 3,
    "content_truncated": false,
    "score": 12.5,
    "match_type": "SYMBOL_DEFINITION",
    "dependency_count": 2,
    "file_hits": 3,
    "context_lines": ["…"], "context_start_line": 4
  }],
  "query": "helper_target",
  "total_results": 1, "offset": 0, "total_matches": 3,
  "has_more": true, "truncated_by_budget": false,
  "elapsed_ms": 0.7, "rank_mode": "full",
  "total_candidates": 12, "candidates_searched": 12,
  "index": { "watching": false, "synced_at_ms": 1791789240000 }
}
```

`match_start`/`match_end` are byte offsets into `content` (which may be a
truncated window of a long line, see `content_truncated`);
`line_match_start`/`line_match_end` are byte offsets into the full line and
`match_column` the 0-based character column, for placing an editor cursor.
`line_number` is 0 for a filename match. `match_type` is `TEXT`,
`SYMBOL_DEFINITION` or `SYMBOL_REFERENCE`. A result from a branch folder
has `branch`, the branch's name; with a branch layout, a search without a
branch filter covers the base only and says so in `scope.note`. `file_hits` is how many hits
the search found in the result's file across all pages (a file cut at a
page boundary shows only some of them on this page);
`file_hits_capped: true` means the file reached the per-file cap and may
hold more. To fetch one file's hits, repeat the search with `include` set to
that path (glob metacharacters escaped as `[*]`). `total_matches` is present when
the search ran to completion; otherwise `truncated_by_budget` is true and
`has_more` means more may exist. `index` says how current the index is; see
[Index freshness](#index-freshness).

With `files=N`, two more fields list the files whose path matches, best
first (file name hits above directory hits, then shorter paths). They are
separate from `results`, which are unchanged:

```json
{
  "files": [{ "file_path": "proj/src/web/api.rs", "score": 8.0, "match_ranges": [[5, 19]] }],
  "total_files": 1
}
```

`match_ranges` are `[start, end)` byte offsets into `file_path`, one per
word of the query (path matching splits it on spaces). Every word must
appear in the shown path (case-insensitive unless `case:yes`, `\` read as
`/`); a word containing `/` may also match the absolute path, so a pasted
absolute path finds its file. `file:`, `lang:`, `include` and `exclude`
filter as for content. See [how matching
compares with grep and ripgrep](book/src/reference/matching.md).

With `hit_files=N`, two more fields list the files the hits are in, whichever
page was asked for. They come in the order the pages of `results` go
through them:

```json
{
  "hit_files": [
    { "file_path": "proj/src/main.rs", "hits": 3 },
    { "file_path": "proj/src/gen.rs", "hits": 200, "capped": true }
  ],
  "total_hit_files": 113
}
```

`capped: true` means the file reached the per-file cap and may hold more.
`total_hit_files` counts every file the search found hits in, also those
beyond `N`. When the search stopped early (`truncated_by_budget`), other
files may have hits too.

### Index freshness

With `watch = false` (the default is `true`), the server indexes the tree when it
starts and does not see files written afterwards. Search then misses text
written after that scan, while `/api/file` and MCP `read_file` read the disk
and already show it. Every search response, `/api/status` and the
`/ws/progress` frames carry `index` so clients can say so:

| Field | Meaning |
|-------|---------|
| `watching` | A file watcher applies edits, renames and deletes as they happen. |
| `synced_at_ms` | When the last full scan of the indexed folders started (Unix ms). Every change made before then is in the index. Absent until the first build or reconcile finishes. |
| `updated_at_ms` | When the watcher last changed the index (Unix ms). |

`GET /api/status?paths=src/a.rs;src/new.rs` also compares each path (at most
100, separated by `;`, as results print them, relative to an indexed folder,
or absolute) with the disk and returns `"paths": [{"path": …, "state": …}]`.
`state` is one of the following:

| State | Meaning |
|-------|---------|
| `current` | The file's modification time and size match what was indexed. |
| `stale` | The file changed after it was indexed. |
| `deleted` | Still in the index but gone from disk. |
| `not_indexed` | On disk but not in the index: written after the last sync, or excluded by the configuration. |
| `not_found` | Neither in the index nor under an indexed folder. |
| `unknown` | Indexed, but its indexed version was not recorded. |

When `watching` is false, the web UI shows "Index synced 6 min ago · watching
off" beside the search time, `fcs` prints the same warning on stderr, and MCP
`search_code` ends with it. Updating the index on request (for example right
after an agent writes a file) is tracked in
[#140](https://github.com/jburrow/fast_code_search/issues/140).

### Query syntax

Plain-text queries (not `regex=true`) are a literal, like `rg -F`: the
query minus its operators is searched for as written.

| Syntax | Meaning |
|--------|---------|
| `fn main` | The phrase `fn main`, exactly one space. Several words are one phrase. |
| `"fn main"`, `-Wall` | Quotes and a leading `-` are part of the text. |
| `file:PATTERN` / `-file:PATTERN` | Only / never paths matching the glob; a bare word matches anywhere in the path, `src/` means everything under `src`. |
| `lang:rust` / `-lang:py` | Only / never files of that language. |
| `case:yes` | Case-sensitive. |
| `word:yes` | Whole words only. |
| `branch:NAME` / `changed:NAME` / `-changed:NAME` | With a branch layout: the code as that branch sees it / only / never its own files; `branch:*` is every branch. Without any of them, a search covers the base only and `scope.note` says so. See [Branch folders](book/src/guides/branches.md). |

### Ranking

Each hit's score combines the match with structural signals (weights in
`src/search/ranking.rs`):

| Signal | Effect |
|--------|--------|
| Line defines a symbol | 3× |
| Exact case | 2× |
| Match at the start of the line | 1.5× |
| File under `src/` or `lib/` | 1.5× |
| Files that import this file | `1 + 0.5·log10(dependents)` |
| Long line | inverse-length damping |
| Test or example path (fast mode) | 0.7× |

Results are in rank order with each file's hits kept together: files in
the order of their best hit, then every hit of that file by score.

### Import graph

The dependency explorer (`/graph.html`) is built on these. Every endpoint
answers from memory under the engine read lock. `file` accepts a display
path (`project/src/main.rs`) or any path `/api/file` accepts. Unknown files
are 404.

Rust `mod foo;` declarations are edges from a parent module to its own
child. They describe structure, not dependencies, and would put every parent
and child in a cycle, so they are left out unless `containment=true` (also
accepted by every endpoint below). A `pub use child::X` re-export is the same
edge, so it is left out too.

| Endpoint | Parameters | Returns |
|----------|------------|---------|
| `GET /api/graph/neighborhood` | `file`, `depth` (1–4, default 2), `limit` (files per level, default 12, max 500), `expand` (comma-separated levels to list up to 500 files, e.g. `-2,1`), `side` (`imports` or `imported_by` walks one side only; default both, where a file in an import cycle sits on its nearer side) | `nodes` (`path`, signed `depth`: negative for files it imports, positive for files importing it; `imports`, `imported_by`, `test`, `cycle`), `edges` among them (`from`, `to`, `cycle`, `containment`), `hidden` (per level: `count` and the shared `folder` or number of `folders`), and `upstream` / `downstream` totals |
| `GET /api/graph/change-impact` | `files` (semicolon-separated, one or more), `limit` (files per group; default 50 and max 500 from `[mcp] graph_default_limit` / `graph_max_limit`) | Every other file that directly or transitively imports any of `files`, flat and nearest first: `files` (as the index shows them), `affected`, `max_hops`, `tests_total` / `code_total`, `tests` and `code` (`path`, `hops`; at most `limit` each, the totals count the rest), `limit`. What MCP `change_impact` and `fcs graph affected` show. 400 when `files` is empty |
| `GET /api/graph/impact` | `file`, `limit`, `expand` | Every file that transitively imports `file`, by distance: `affected`, `levels`, `tests_total`, `tests` (up to 200, nearest first), plus `nodes` / `edges` / `hidden` as above |
| `GET /api/graph/path` | `from`, `to` | The shortest import chain as `files` (each imports the next). When there is none from `from` to `to`, the reverse chain with `reversed: true`; `found: false` when neither exists |
| `GET /api/graph/modules` | — | The graph collapsed to folders: `folders` (`files`, `imports`, `imported_by`, `cycle`) and `edges` (`from`, `to`, `count` of file imports, `cycle`); `unresolved_imports`, the imports that resolve to no indexed file, and `unresolved_local`, those of them written as a path into the project (`./x`, `.x`, `crate::`, `@/`), which point at a broken import or a form fcs does not resolve. Cached until the index changes |
| `GET /api/graph/imports` | `file` | The file's import statements: `line` (1-based), `spec` as written, the indexed `target` it resolves to (`null` for packages, the standard library and files outside the index), `containment` |
| `GET /api/graph/files` | `q` (case-insensitive substring), `limit` (default 100, max 1000) | `files` most connected first, with `imports` / `imported_by`, and the `total` that matched |

Imports are resolved for Rust (`crate::`, `self::`, `super::`, sibling
modules and the crate's own name), Python and JavaScript/TypeScript.

### Symbols for editors

Two endpoints give an editor what its symbol features need, so an
extension can implement them over fcs: VS Code's `WorkspaceSymbolProvider`
(Ctrl+T) from `/api/symbols` and `DocumentSymbolProvider` (outline,
breadcrumbs) from `/api/outline`, or LSP `workspace/symbol` and
`textDocument/documentSymbol`.

Positions come both ways. `line` is 1-based, as in search results.
`range` and `selection_range` are LSP ranges: 0-based `line`, `character`
in UTF-16 code units, end exclusive, ready for `new vscode.Range(...)`.
`kind` is a name and `lsp_kind` the LSP `SymbolKind` number (VS Code's
`SymbolKind` is one less). `container` is the definitions a symbol sits
inside, outermost first, joined with `.` (`Model.save`, `net.Server` for a
method in `impl Server` inside `mod net`).

#### `GET /api/symbols`

| Parameter | Default | Description |
|-----------|---------|-------------|
| `q` | required | The name or part of it. Empty returns nothing. No query syntax: `file:` and the like are part of the name. |
| `max` | 50 | Page size, as `/api/search` (`search.default_page_size`, at most `search.max_page_size`). |
| `offset` | 0 | Definitions to skip (at most `search.max_page_offset`). |
| `case` | false | Compare case exactly. |
| `fuzzy` | false | Also match names that hold the query's letters in order (`srchEng` finds `SearchEngine`); case is ignored. They rank after every name that holds the query whole. It checks every distinct name in the index, so it costs more as the index grows: 1.5 to 2.6 ms more per query on tokio + Django (same run as the outline timings below). VS Code asks providers for exactly this relaxed matching (it re-scores what they return but cannot show what they leave out), so a `WorkspaceSymbolProvider` should turn it on. |
| `kind` | all | Comma-separated kinds to keep: `function`, `method`, `class`, `struct`, `enum`, `interface`, `trait`, `type`, `module`, `macro`, `field`, `property`, `constant`, `variable`. |
| `include` / `exclude` | none | Semicolon-separated path globs, as `/api/search`. |

The answer: `symbols`, best first, each with `name`, `kind`, `lsp_kind`,
`container` (absent at the top level), `file_path` (as search results
show it; what `/api/file` and `/api/outline` take), `line`, `column`
(0-based characters, as `match_column`), `selection_range` (the name),
`score`, and `stale: true` when the file changed since it was indexed and
the name is no longer on its line (the indexed position is given; the
definition is still listed). Then `total` (every matching definition, on
every page), `offset`, `next_offset` when more exist, `indexing: true`
while the index is still being built (files not indexed yet cannot
match), and `elapsed_ms`.

Ranking is symbol search's: an exact name (ignoring case) first, then
names that start with the query, then names that contain it, then fuzzy
matches; within each, types and functions above variables and constants,
a Rust `impl` block below its type, and files by the same file score as
every search. Ties go by path, then line. Unlike symbol mode of
`/api/search`, which lists matching lines, every definition is its own
row, and file names are not symbols here.

To turn a result into a VS Code `SymbolInformation`, use `selection_range`
as the location's range. Its whole declaration is in `/api/outline` for the
file, if the editor wants it (`resolveWorkspaceSymbol`).

#### `GET /api/outline`, `POST /api/outline`

`GET /api/outline?file=PATH` outlines an indexed file as it is on disk
(`file` as search results show it; a unique suffix works; 404 when it is
not indexed). `POST /api/outline` with `{"file": PATH, "content": TEXT}`
outlines the text sent, such as an editor's unsaved buffer; `file` picks
the language and need not be indexed.

The answer: `file`, `supported` (false when fcs does not parse that
language, so an empty outline means "unsupported", not "no definitions"),
`total` (definitions at every depth) and `symbols`, the top-level
definitions in source order. Each has `name`, `kind`, `lsp_kind`,
`container`, `line`, `range` (the whole declaration: Python decorators and
a JavaScript `export` included, Rust attributes not), `selection_range`
(the name) and `children`, nested the same way. These map one to one onto
VS Code's `DocumentSymbol`.

The file is parsed on each request (the index keeps where a definition
starts, not where it ends). Measured on tokio 1.45.0 and Django 5.2 (the
3,527 Rust and Python files, one 4-core cloud VM, 2026-12-03): median
0.4 ms, 95th percentile 5 ms, and 76 ms for the largest file (375 KB).

#### Limitations

Containers and kinds come from the syntax tree, file by file, not from a
compiler:

- A C++ method defined outside its class (`void Widget::draw() {}`) is
  named `Widget::draw` and has no container.
- PHP `namespace App;` (the statement form, without braces) is not a
  container; `namespace App { ... }` is.
- A Rust `impl Foo<T>` block is a symbol of kind `class` named `Foo<T>`;
  the methods in it have container `Foo`. A Go method's container is its
  receiver type.
- Rust items inside a macro call (`cfg_if! { ... }`) are found, but on
  the macro's first line their column can be off.
- Struct fields, enum variants and local variables are symbols only
  where the language's tags query reports them (for example C# properties
  and PHP properties are, Rust struct fields and Python class attributes
  with a type annotation are not).
- `/api/symbols` searches the index, so it sees files as they were last
  indexed; only `POST /api/outline` sees unsaved text.

### `POST /api/impact`

For each function, class, method, type or constant a unified diff changes,
the files that use it. The body is JSON:

| Field | Default | Meaning |
|---|---|---|
| `diff` | required | A unified diff, as `git diff` prints it (8 MiB at most) |
| `root` | none | The folder the diff's paths are relative to, on the server's machine. Without it, paths are matched as display paths, then as unique path suffixes |
| `max_files` | 200 | Files listed per changed symbol (0 = all) |
| `max_lines` | 3 | Use lines listed per file (0 = all) |

The response:

- `files`: each file in the diff, with `status` (`modified`, `added`,
  `deleted`, `renamed`), the `indexed_path` it was matched to, how many
  changed `symbols` it holds, `module_lines` (changed lines outside every
  definition, not traced) and a `note` when it was not analysed (not
  indexed, or the indexed copy matches neither side of the diff).
- `symbols`: per changed symbol, `name`, `qualname` (`Class.method`),
  `kind` (`function`, `class`, `type`, `constant`, `method`, `field`),
  `change` (`added`, `modified`, `removed`), `signature` (a changed line is
  in its signature), `line`, the `names` searched (renames found are added),
  `scope` (`importers`, `all_importers` for members, `repository` for a
  language without an import graph, `none`), `total_files`, `tiers`
  (`reference`, `code`, `text` file counts), `users` and `notes`.
- Each user: `path`, `tier` (its best line's), `names_owner` (members: the
  file also names the class), `in_diff`, `test`, `lines` (`line`, `column`,
  `text`, `tier`, and the reference `kind`) and `total_lines`.
- `total_files`: the distinct files using any changed symbol; `notes`.

Totals count every file found; `users` and `lines` are capped by
`max_files` and `max_lines`, and a capped symbol has a note saying so. A
body that holds no file changes is a 400. The method, what it misses and
its measured accuracy: [Diff impact](book/src/reference/impact.md).

## MCP (coding agents)

The web server also speaks the [Model Context Protocol](https://modelcontextprotocol.io)
at `/mcp`, so a coding agent can use the index instead of grepping: search,
read files with line numbers, and walk the import graph. Point the agent at
the URL:

```bash
claude mcp add --transport http fast_code_search http://127.0.0.1:8080/mcp
```

For clients that only launch local commands, `fcs mcp` relays MCP over stdio
to the same endpoint (it finds the server like every `fcs` command:
`--server`, `$FCS_SERVER`, the configuration, then `http://127.0.0.1:8080`):

```json
{ "mcpServers": { "fast_code_search": { "command": "fcs", "args": ["mcp"] } } }
```

| Tool | Arguments | What it returns |
|------|-----------|-----------------|
| `search_code` | `query` (the [query syntax](#query-syntax)), `mode` (`text`, `regex`, `symbols`, `references`), `include` / `exclude` globs, `limit` (default 50, max 1,000: `mcp.default_limit` / `mcp.max_limit`), `offset` (page on from there), `max_files`, `context` (0–5), `branch` / `changed` (branch layout only); an old client's `rank` is accepted and ignored | `path:line:column: line` per hit, with the match count and, when more exist, the `offset` of the next page; in text and regex mode up to 20 files whose path matches are listed first (`mcp.file_matches`) |
| `read_file` | `path`, `start_line`, `end_line` | Numbered lines, 200 by default and at most 1,000 (`mcp.read_file_lines` / `mcp.max_read_file_lines`), with how to continue |
| `file_dependencies` | `path`, `direction` (`in`, `out`, `both`), `depth` (1–4), `limit` | Files it imports and files importing it, by distance, with the line of each direct import |
| `change_impact` | `paths` (one or more), `limit` | Every file that transitively imports any of them, nearest first, split into tests and other code |
| `diff_impact` | `diff` (unified diff), `root` (optional), `max_files` (default 50, 0 = all), `max_lines` (default 2) | For each symbol the diff changes, the files that use it, best first, with use lines and tiers. See [`POST /api/impact`](#post-apiimpact) |
| `import_path` | `from`, `to` | The shortest chain of imports between two files, either way round |
| `dependency_overview` | `directory` (optional), `limit` | The most connected folders, the heaviest folder-to-folder imports, folder cycles and hub files |
| `list_branches` | `query` (a glob, or text a name contains), `limit`, `offset` | Branch folders by name with their file counts, when the server has a [branch layout](book/src/guides/branches.md) |
| `index_status` | `paths` (optional, at most 100) | When the index last synced with disk and whether file watching is on, plus, for each path, whether it is current, stale, not indexed yet or deleted. See [Index freshness](#index-freshness) |

Every tool is read-only and answers from the same handlers as the REST API,
so it shares their search permits, deadlines and caps, and every tool has
an `fcs` command that prints the same text (see the table in
[CLI.md](CLI.md#reading-files-and-walking-the-import-graph)). Results use the
root-relative paths search results print, and lists are capped with a note
saying what was left out. The graph tools say which languages have import
edges (Rust, Python, JavaScript/TypeScript), so an empty answer for another
language is not mistaken for "unused".

Transport details: each JSON-RPC message is a `POST /mcp` answered with
`application/json` (notifications get `202`); there is no event stream
(`GET /mcp` is `405`) and no session. Requests carrying a browser `Origin`
are refused with `403` unless it is a loopback address, the server's own
address, or listed in `cors_origins`, so a web page cannot drive a local
server through the visitor's browser. Like the REST API, `/mcp` has no
authentication: anyone who can reach the web port can read the index.

## gRPC

gRPC has no diff impact call; use `POST /api/impact`, MCP `diff_impact` or
`fcs impact`.

The schema is [`proto/search.proto`](../proto/search.proto): `Search`
streams `SearchResult` messages with the same fields and modes as REST
(`is_regex`, `symbols_only`, `references`, `case_sensitive`,
`whole_word`, `include_paths`, `exclude_paths`, `rank`, `offset`,
`deadline_ms`), and `Index` adds paths under the configured roots. The
standard `grpc.health.v1` service is served too. A minimal client:
[`examples/client.rs`](../examples/client.rs) (`cargo run --example client`).

Limits match REST: `offset` ≤ `max_page_offset`, fast ranking opens
`fast_rank_files`, the search semaphore is shared with
the REST side, and every search runs under a deadline derived from the
request timeout.

## Server command line

```
fast_code_search_server [OPTIONS]

  -c, --config <FILE>       Configuration file
  -a, --address <ADDR>      gRPC listen address (overrides config)
      --web-address <ADDR>  Web UI / REST listen address (overrides config)
  -i, --index <PATH>        Additional path to index (repeatable)
      --no-auto-index       Skip indexing on startup
      --no-grpc             Do not start the gRPC API (same as enable_grpc = false)
      --single-port         Serve gRPC on the web port too (same as single_port = true)
      --init <FILE>         Write a documented template configuration and exit
      --static-dir <DIR>    Serve the UI from disk (development)
  -v, --verbose             Debug logging
```

Configuration discovery: `--config`, then `$FCS_CONFIG`, then
`./fast_code_search.toml`, then `~/.config/fast_code_search/config.toml`.
The first log lines say which file was used (or that none was found and
the defaults apply) and any warnings about it.

If one of the ports cannot be bound, the server logs which port and keeps
running on the other API; it exits only when neither could start. The
diagnostics page and `/api/health` report the failure.

## Configuration file

`fast_code_search_server --init config.toml` writes a fully commented
template. The keys that matter most:

```toml
[server]
address = "127.0.0.1:50051"       # gRPC
enable_grpc = true                # false (or --no-grpc) for web UI / REST / fcs only
single_port = false               # true (or --single-port): gRPC on web_address too, one port
web_address = "127.0.0.1:8080"    # REST + web UI
enable_web_ui = true
max_concurrent_searches = 64      # shared by REST and gRPC; beyond it: 503 / RESOURCE_EXHAUSTED
request_timeout_secs = 30         # searches get an engine deadline just under this
fast_rank_files = 2000            # files fast ranking opens by default (0 = all)
max_fast_rank_files = 0           # most a request may ask for with max_files (0 = no limit)
max_page_offset = 100000          # deepest offset a client may page to (0 = no limit)
cors_origins = []                 # e.g. ["https://ide.example.com"]; empty = same-origin only

[indexer]
paths = ["~/work", "/srv/repos/other"]     # ~ expands; relative paths resolve against this file
exclude_patterns = ["**/node_modules/**", "**/target/**", "**/.git/**"]
include_extensions = []           # empty = every text file; ["rs", "py"] to restrict
max_file_size = 10485760          # bytes; 0 = default
respect_gitignore = true
show_root_name = true             # false: src/main.rs instead of myapp/src/main.rs (one path only)

index_path = "~/.local/share/fast_code_search/index.fcsidx"   # persist across restarts
save_after_build = true
checkpoint_interval_files = 20000
watch = true                      # follow edits, renames, deletes
save_after_updates = 100          # save after this many watched file changes
```

`--init` writes every key with its default, and sets `index_path` from the
template's own name (`--init work.toml` gives
`~/.local/share/fast_code_search/work.fcsidx`). Without `index_path` the
index lives only in memory and is rebuilt on every start; the startup log
warns about it.

Only one server writes an index. A server holds a lock on
`<index_path>.lock` and records its PID and addresses in
`<index_path>.lock.owner`; a second server given the same `index_path`
logs who owns it, loads the index read-only and never saves. Give each
configuration its own `index_path`.

At startup and before each save the server checks free space and free
inodes on the filesystem holding the index (and inodes where indexed
source lives), and warns when either is low.

`[diagnostics] capture = true` makes the server write a JSON file whenever
it is slow (a search over `slow_search_secs`, a lock wait over
`lock_wait_secs`) or stuck (no progress for `stall_secs`), saying what it
was doing; `fcs diagnose` summarizes them. Off by default; see the book's
[Diagnostic captures](book/src/guides/diagnostic-captures.md).

`[indexer.branches]` indexes a folder whose child folders are branches of
a base tree, each holding only the whole files the branch changed:

```toml
[indexer.branches]
root = "/data/branches"   # every folder directly in it is a branch
base = "/data/main"       # what they change; branch:NAME overlays NAME on it
symbols = false           # branch files are text only (default)
rescan_secs = 300         # how often the branch folders are checked (0 = never)
```

See [Branch folders](book/src/guides/branches.md).

Changing exclude patterns, extensions, the size cap or a `.gitignore` takes
effect on the next start: files that are no longer eligible are dropped
when the persisted index is reconciled.

## Exit codes and errors (CLI)

`fcs` exits 0 when it printed at least one match, 1 when the search found
nothing, and 2 on error (bad arguments, invalid regex, server error, no
server and no index). See [CLI.md](CLI.md).
