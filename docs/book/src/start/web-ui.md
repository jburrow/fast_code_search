# Web UI

The server embeds a single-page UI at its web address (default
<http://127.0.0.1:8080>). Nothing to install or build; it is served from
the binary.

It needs a browser from 2023 or later: Chrome or Edge 111, Safari 16.4,
Firefox 128, the versions Tailwind CSS 4 supports. Its styles use CSS
features such as cascade layers that older browsers ignore, so the page
can load there with parts of its styling missing.

<img src="https://raw.githubusercontent.com/jburrow/fast_code_search/main/docs/images/demos/search.gif" alt="Typing TrigramIndex: the struct definitions rank first, the file viewer opens at the match, then a quoted phrase search for fn main" style="max-width:100%">

## Searching

- Type and press Enter (or wait: the page searches as you type after a short
  pause). `Ctrl`/`Cmd`+`K` focuses the box from anywhere; `/` does too.
  Focusing the box lists recent searches (kept in this browser): one
  counts once you press Enter, pause for two seconds or move on to the
  results.
- While the box is empty the page offers up to four searches to try (in some
  files, in one language, a regex, a definition) and your last five. The
  examples are ones that find something in your index: the page tries them
  first, once per browser tab, and leaves out any that find nothing.
- As you type the start of a filter (`fi`, `la`, `ca`, `wo`, or `-f` and
  `-l` to leave files out), the box offers it with a line on what it does;
  after `lang:` it lists the languages. Pick one with ↓ and Enter, or a
  click. It is only an offer: Enter without ↓ searches for what you typed.
  **REGEX** has no filters, so nothing is offered there.
- The header says how many files are indexed, from which folders, and
  whether the index is up to date. Click it for the Index page.
- **REGEX**, **SYMBOLS** and **REFERENCES** switch modes; **FILTER** opens
  page size, context lines and the path filters (**SEARCH ONLY
  IN** and **SKIP PATHS**: globs separated by `,` or `;`). While a path
  filter is set, FILTER shows a count and the summary line shows each filter
  with an × to remove it. Path filters and modes are remembered between
  visits, but never applied to a link that holds a search.
- **MATCH CASE** (`Aa`) matches upper and lower case exactly in text, regex
  and symbol searches; off, case is ignored. **REFERENCES** always match
  case. The summary line
  says which applied ("ignoring case" or "matching case").
- What you type is searched for as written, like `rg -F`: several words are
  one phrase, and quotes and a leading `-` are part of the text. The
  [operators](../reference/query-syntax.md) `file:src/`, `lang:rust`,
  `case:yes` and `word:yes` narrow it.
- Results are grouped by file, best hit first, with every query term
  highlighted from the server's match offsets. **Load more** pages through
  the rest; the summary line says how many matches exist and whether the
  scan was cut short by its budget. Files are read best first; when the
  server limits how many (`search.fast_rank_files`), the summary says
  "Searched N of M files" and **SEARCH ALL FILES** opens the rest (or as
  many as the server allows).
- Results are in rank order with each file's hits together (see
  [Ranking](../how-it-works/ranking.md#result-order)). Every search is
  ranked; there is no unranked mode. **BEST MATCHES FIRST** in the summary
  line opens a short explanation of the order and of what happens on a
  very broad search. A file cut at the
  end of a page says so: its badge reads "3 of 7 hits", and **Show 4 more
  hits in this file** under its code fetches the rest in place. "7+" means
  the file reached the per-file cap and may hold more.
- Every file with hits is listed beside the results, best first and in the
  same order, each with its number of hits, so you can see what else there
  is when one file fills the first page. The file you are reading is marked.
  Click one to go to its hits. If **Load more** has not reached it yet, its
  hits are fetched and shown below **Load more**, with a note saying how
  many files rank in between; loading more moves it into its place. The
  first 200 files are listed and a button at the end shows the rest. The
  heading says "113+ files" when the search stopped at a limit, and a note
  under the list says which. **Hide files** above the results removes the
  column (kept in this browser). On a narrow screen the list is folded
  above the results.
- Files whose *path* matches the query are listed above the files with
  hits, so typing or pasting `src/web/api.rs` (or just `api.rs`)
  finds the file even when no line mentions it. File names rank first;
  click a path to open the file. Five show at first, **Show more** lists
  up to fifty. Text and regex searches only. The count above the results
  includes them ("1 RESULT · 2 PATHS MATCH").
- The URL carries the query, modes and path filters. A link shows everyone
  the same search, whatever modes and filters they used last; only page
  size and context lines stay the reader's own. Back
  returns to the previous one. The browser tab is named after the query, or
  after the file when one is open.

**SYMBOLS** keeps only the lines that define the name; **REFERENCES**
lists every place it is used:

<img src="https://raw.githubusercontent.com/jburrow/fast_code_search/main/docs/images/demos/references.gif" alt="SearchEngine as a text search, then with SYMBOLS, then with REFERENCES" style="max-width:100%">

## Regex help

- The **?** next to **REGEX** opens a cheat-sheet: common patterns you can
  run with one click, and the rules that catch people out (regex is
  case-sensitive, `{ ( . *` and friends need a `\` to match literally,
  spaces are exact).
- When a search finds nothing, the page tries close variants (flexible
  spacing, ignoring case, the same text without regex, regex for a
  plain query that looks like one, or two or three words in any order on
  one line) and offers the ones that find something. It also says when a
  filter did not do what it looks like: `lang:nosuch` is not a language
  name, so it only matches files ending in `.nosuch`, and `path:src` is
  text here (use `file:src`). With **REGEX** on, `lang:`, `file:` and the
  other operators are part of the pattern, not filters, and it says so.
- An invalid regex shows where the pattern is wrong and offers to search
  the text literally or with its special characters escaped.

<img src="https://raw.githubusercontent.com/jburrow/fast_code_search/main/docs/images/demos/regex.gif" alt="The regex cheat-sheet, an unclosed group with suggested fixes, and a regex that finds nothing with an Ignore case suggestion" style="max-width:100%">

## Reading results

- Each hit shows its line with the line number in a gutter and one line of
  context either side (change it under **Filter**: *Match only* up to ±5;
  the browser remembers your choice). Definitions and references are
  tagged. Hover the ↗ icon at the end of a hit to preview the whole file;
  click the icon (or anywhere in the preview) to keep it open until
  Escape, a click outside it or its ×. A kept preview does everything the
  file viewer does (go to definition, select a line, Copy link, Explore
  imports); **Expand** shows the same file in the large viewer. Click the line number to open the file there, or the file name
  to open it at its first hit; copy and the dependency explorer link show
  when you hover the file.
- The file viewer and the preview mark every line the query matches in a
  strip beside the scrollbar; click the strip to jump to the nearest one.
  The browser's Back button closes the viewer and keeps the results as they
  were; Forward opens it again.
  Click a line number to select that line; **Copy link** copies a URL that
  reopens the search with the file at that line. Large files open in a
  window of lines with "Show more" at either end.
- Ctrl+click (⌘+click on a Mac) a name in the file viewer, the preview or a result to
  open its definition; holding the key underlines what you can click. One
  definition opens directly, several open a list, and a name with no
  definition is searched for as text. Each jump in the viewer leaves a
  **Back** step (also Alt+←). Double-click a name for a menu with
  **Definition**, **References** and **Search**.
- The **deps** chip on a file opens its importers and imports. The tree
  icon on a result (and **Explore imports** in the file viewer) opens the
  file in the dependency explorer.
- The copy button on a file puts its path on the clipboard; **Copy
  path:line** in the viewer adds the selected line.

### The file viewer

The buttons above the file act on the selected line (the marked one):

- **↑ 3 of 81 ↓** steps through the lines of the whole file that match the
  search, going round at either end. On a line that is not a match it says
  how many there are.
- **Outline** lists what the file defines, nested as in the source, with
  the definition around the selected line marked. Click one to go there. It
  stays open for the next file you view. Kinds of file fcs does not parse
  say so.
- **Open in editor**, or **Open on github.com** and the like, shows when
  the server has a [`source_link`](../guides/configuration.md#open-files-in-an-editor-or-code-host).

### Keyboard

`?` (or **Shortcuts** above the results) lists these on the page:

| Where | Key | Does |
|---|---|---|
| Anywhere | `/` or Ctrl+K (⌘K) | Go to the search box |
| Search box | ↓ | To the filters offered, if there are any; else into the results, once they are for what the box says |
| Search box | ↑ | Recent searches containing what you typed |
| Search box | Esc | Close the recent searches; again to leave the box |
| Results | `j` `k` or ↓ ↑ | Next or previous hit |
| Results | `J` `K` | First hit of the next or previous file |
| Results | Enter | Open the file at the hit |
| Results | `f` | To the list of files, at the one you are in |
| List of files | `j` `k` or ↓ ↑, Enter, Esc | Move, go to the file's hits, back to the results |
| Results, viewer | `c` | Copy `path:line` |
| Results, viewer | `e` | Open in the editor or code host, if set up |
| Viewer | `n` `p` | Next or previous match |
| Viewer | `o` | Show or hide the outline |
| Viewer | Alt+← | Back after a jump to a definition |
| Viewer | Esc | Close |

`j` stops at every hit in rank order. Where a file has more hits than are
shown it stops at **Show N more hits**, and after the last hit at **Load
more**; Enter on either fetches them.

For screen readers each hit is announced with its line number and code, and
each file is a heading. The recent searches are a grid: ↓ ↑ pick one, and
its remove button is reached with Tab. In the dependency explorer the views
and the file list are one Tab stop each; arrow keys move inside them.

## Dependency explorer

**Graph** (`/graph.html`) shows the import graph around one file, next to
its source. Pick a file on the left (most connected first) and switch view:

- **Neighbourhood**: what the file imports on the left, what imports it on
  the right, up to four hops each way. Busy levels fold into "+N more";
  click to list them.
- **Impact**: every file a change could reach, level by level, and the test
  files among them.
- **Path**: the shortest chain of imports between two files.
- **Module map**: folders laid out so each only imports folders to its
  left; red marks import cycles.

Above the source are the files that import it and the files it imports, ten
of each, most connected first. **Show all 61** lists the rest in place, in
a box that scrolls. The server lists at most 500 for one side; over that
the link says "Show 500 of 799" and the list ends with "+299 more".

Click a box to read the file (import lines are marked beside its
scrollbar) and a line to open the import statement it stands for; double-click (or Enter) to centre the graph on it. Import lines
in the source are highlighted and link to their target; imports of
packages and the standard library are marked *external*. **Search these
files** runs a keyword search limited to the files on screen.

Rust `mod foo;` declarations (and `pub use foo::X` re-exports of a child
module) are hidden by default since they are structure rather than
dependencies; **Show mod declarations** brings them back. Imports are
resolved for Rust, Python and JavaScript/TypeScript.

Files of the
same name show as much of their folder as it takes to tell them apart, such
as `cache/tests.py`; hover one for the full path.

For JavaScript/TypeScript, tsconfig `paths` and `baseUrl`, workspace
packages imported by name and, without a tsconfig, the repository root are
followed; [How the import graph is built](../how-it-works/dependency-graph.md)
has the details.

<img src="https://raw.githubusercontent.com/jburrow/fast_code_search/main/docs/images/demos/graph.gif" alt="The dependency explorer centred on src/search/engine/mod.rs, previewing ranking.rs, then the Impact view" style="max-width:100%">

## Themes

The first time you open the UI it asks you to pick a theme (not when you
follow a link to a search or a file: it waits for a plain visit); hover an option
to try it on the page (moving off it puts your theme back) and click it
to use it. **Bold** (the default) has capitalised labels and
hard edges; **Corporate** and **Corporate dark** are quieter, with sentence
case and rounded corners. Change it any time with the palette button in the
header, which previews on hover the same way. The choice is kept in your browser. On a shared server,
`default_theme` sets the theme for people who haven't chosen one and
`theme_picker = false` skips the first-run question (see
[Configuration](../guides/configuration.md)).

## Other pages

- **Index** (`/diagnostics.html`): what is indexed and how current it is,
  then every file extension, folder and exclude pattern. **Files not
  indexed** counts on request the files that were left out and says why
  (binary, too large, not UTF-8, excluded, another extension), with
  examples; see
  [Checking a live index](../guides/checking-the-index.md#files-that-are-not-indexed).
  Below are the **Service** card (whether the web UI and gRPC started, and
  where the index is saved, or that it is memory only or read-only), the
  background check against the disk, and self-tests that search for sampled
  files. Startup and storage problems are listed at the top of the page.
  When there are some, the search page shows "Server
  started with N problems" with a link to it.
- **Docs** (`/docs.html`): a one-page cheat sheet (query operators, regex,
  keys, `fcs` and MCP, the main API calls) with links into this book.

The UI talks to the same `/api/search` you can call yourself, so anything
it shows is available to scripts.
