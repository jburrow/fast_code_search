---
name: fcs
description: Search, read and trace the import graph of a codebase indexed by a fast_code_search server, through the `fcs` command. Use instead of grep/rg/find for code search, finding definitions and call sites, reading files with line numbers, and finding what a change can break.
---

# fcs: fast code search from the shell

`fcs` is the command-line client of a fast_code_search server. The server
keeps a trigram index, the symbols and a file-level import graph of the
codebase in memory, so a search over a large repository answers in
milliseconds and comes back **ranked**: definitions, exact case, whole
words, source files and files many others import come first.

Every MCP tool of the server has an `fcs` command that prints the same text,
so this skill gives you what the MCP server gives, through Bash.

## Before you start

1. Check that `fcs` runs and reaches a server:

   ```bash
   fcs status
   ```

   It prints the server URL, whether it is reachable, how many files it
   holds and when the index last synced with the disk.
2. If the server is not at the default (`http://127.0.0.1:8080`, or the
   configuration's `web_address`), point at it for every command:

   ```bash
   export FCS_SERVER=https://code.example:8080   # or: fcs --server URL …
   ```

   Behind an authenticating proxy, `FCS_TOKEN` is sent as a bearer token.
3. If `fcs status` says the server is not reachable, tell the user; do not
   start a server yourself. Fall back to `rg` / `grep` and say so.

Paths in the output are root-relative (`project/src/main.rs`, or
`src/main.rs` when the server hides the root folder's name). Pass them back
to any command as printed; a unique suffix such as `src/main.rs` also works.

## Searching

```bash
fcs 'fn parse_query'                  # literal text, like rg -F -i: the words are one phrase
fcs -s 'ParseError'                   # match case exactly (text ignores case by default)
fcs -w 'id'                           # whole words only
fcs -e 'fn\s+parse_\w+\('             # a Rust regex, matched per line (case-sensitive)
fcs symbols parse_query               # definitions only
fcs refs SearchEngine                 # call sites and type mentions
fcs refs 'parse_query kind:call'      # one kind: kind:call, kind:type, kind:value, kind:attribute
fcs 'TODO' -g 'src/**/*.rs' --exclude 'src/generated/**'
fcs 'lang:python import requests'     # query operators: file:, -file:, lang:, case:yes, word:yes
fcs -C 3 'unsafe'                     # 3 lines of context around each hit
fcs -l 'deprecated'                   # every file that matches, once, best first
fcs --rdeps src/config.rs:2 'max_files'   # only config.rs and what imports it, up to 2 imports away
fcs --deps src/main.rs 'spawn'        # only main.rs and the files it imports
```

Output, when not on a terminal, is one hit per line: `path:line:col:text`.

**Every result is ranked and may be paged.** Read stderr: when more hits
exist, `fcs` says so there, for example
`fcs: showing 50 hits of 312; more exist: raise -n (up to 1000) or page with --offset 50`.
Never treat a capped page as the complete answer. Ask for more with
`-n 200`, or the next page with `--offset 50`. A line starting
`fcs: results capped` names a server limit that cut the search (a file limit
or a time limit); raise `--max-files` when it says the file limit stopped
it.

Quoting: put a query that starts with `-` after `--` (`fcs -- -Wall`). The
words `search refs symbols impact read graph status mcp check diagnose` are
commands; to search for one of them, write `fcs search read`.

Exit status: 0 = something found, 1 = nothing found, 2 = error (bad
arguments, bad regex, server error).

## Reading files

```bash
fcs read src/main.rs                  # whole file, numbered
fcs read src/main.rs:120-180          # lines 120 to 180
fcs read src/main.rs:142:9            # a search hit pasted as it is: from line 142
fcs read src/main.rs --start 120 -n 40
```

When it stops before the end it says how to continue
(`… 300 more lines; continue with --start 181`). `fcs read` reads the file
from the disk as it is now, even when the index is behind.

## The import graph (Rust, Python, JavaScript/TypeScript)

```bash
fcs graph deps src/search/engine.rs              # what it imports and what imports it, with import lines
fcs graph deps src/search/engine.rs --direction in --depth 2
fcs graph affected src/config.rs src/utils.rs    # every file a change to these can reach, tests apart
fcs graph path src/web/api.rs src/config.rs      # the chain of imports connecting two files
fcs graph overview                               # the most connected folders, cycles, hub files
fcs graph overview src/search
fcs impact                                       # for each function/class your uncommitted diff changes, the files that use it
fcs impact main                                  # the same for main..working tree
```

Imports are resolved only for Rust, Python and JavaScript/TypeScript; for
other languages an empty answer means "no data", not "unused". Lists say how
many files they left out (`… 36 more (raise --limit to see them)`).

## Is the index current?

```bash
fcs status src/new_module.rs tests/test_new.py
```

says, for each path, whether the indexed copy is current, stale, not indexed
yet or deleted. Use it after writing a file and before trusting a search
that should find the new text. Without file watching the server only knows
the files as of its last scan, and searches then end with a note on stderr
saying how old the index is.

## Recipes

- **Find a definition, then read it**: `fcs symbols NAME`, then
  `fcs read PATH:LINE` on the best hit.
- **Before changing a function's signature**: `fcs refs NAME` for the call
  sites; after editing, `fcs impact` for the files that use what changed,
  and `fcs graph affected PATH` for the tests to run.
- **Orient in an unfamiliar repository**: `fcs graph overview`, then
  `fcs graph deps` on the hub files it lists.
- **Machine-readable output**: add `--json` to any command for the REST
  API's JSON instead of text.

## When to use something else

- Files outside the indexed folders, or binary files: use `rg`.
- A file you just wrote that `fcs status PATH` reports as not indexed yet:
  `rg` it, or wait for the watcher.
- `fcs` searches hidden files that `rg` skips by default, so it can find
  more than `rg` does; matches are otherwise those of `rg -F` (see the
  project's `docs/book/src/reference/matching.md` for the full list of
  differences).
