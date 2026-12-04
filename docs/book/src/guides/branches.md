# Branch folders

Some teams keep many variants of one code base as plain folders: a base
tree (main), and next to it a folder per branch that holds only the files
the branch changed or added, each as the whole file. fcs can index that
layout and search it the way each branch sees the code. Nothing here
depends on git or any other version control: a branch is a folder.

```text
/data/main/                    the base: an ordinary indexed root
  src/billing/tax.py
  src/billing/invoice.py
/data/branches/                the branch root
  feature-1234/                a branch: only the files it changed or added
    src/billing/tax.py         feature-1234's whole copy of src/billing/tax.py
  release-2026-11/
    src/billing/invoice.py
    src/billing/new_rates.py   a file the branch added
```

## Configure it

```toml
[indexer]
paths = ["/data/main"]

[indexer.branches]
root = "/data/branches"   # every folder directly in it is a branch
base = "/data/main"       # what the branches change
symbols = false           # branch files are text only (the default)
rescan_secs = 300         # how often the branch folders are checked for changes
```

`root` and `base` are indexed like any path in `paths` (they are added to
it when missing). Paths inside a branch folder must be the same as in the
base: `feature-1234/src/billing/tax.py` replaces `src/billing/tax.py`.

## Search a branch

A search without a branch filter covers the base only: the branch folders
are left out, and the reply says so (the web UI's **Branch folders not
searched** label, `scope.note` in the API's JSON, a note in MCP and `fcs`, the
`fcs-scope-note` header on gRPC).
Name a branch, or all of them, to search the branch folders:

| Write | To search |
|---|---|
| `rate` | the base only |
| `rate branch:*` | the base and every branch: every branch's view together |
| `rate changed:*` | every file in every branch folder, without the base |
| `rate branch:feature-1234` | the code as `feature-1234` sees it: its own files, plus the base's files at every path it does not hold. Other branches are left out. |
| `rate changed:feature-1234` | only the files `feature-1234` holds |
| `rate -changed:feature-1234` | the base and every other branch's files |
| `rate branch:release-*` | the union of every matching branch's view: a base file is left out only when every one of them holds its path |
| `rate changed:release-*` | every file any matching branch holds |

A name is a folder name, or a glob over folder names (`*`, `?`, `[...]`;
write `[*]` for a literal `*`). Names are matched exactly as written. A
filter that names no branch is an error that says so, never an empty
result, and so is a branch filter on a server without `[indexer.branches]`.
Several `branch:` filters give the union of their views; `branch:` and
`changed:` narrow each other.

Each result from a branch folder names its branch (the web UI's
**branch** tag, `branch` in the API's JSON and gRPC result).

A branch folder with no files yet is a branch that looks exactly like the
base: `branch:NAME` shows the base, `changed:NAME` finds nothing. Folders
are read from the branch root after the startup build and after each
check of the branch folders (below), so a new empty folder becomes a
branch at the next check.

The same filters are parameters wherever a query is: `branch` and
`changed` on `/api/search` (semicolon-separated), `--branch` and
`--changed` on `fcs search`, `branch` and `changed` on MCP `search_code`
and on the gRPC `SearchRequest`. Use them in regex mode, where the query
is not read for operators, and for a branch name that holds a space.

To find a branch: `fcs branches PATTERN`, `GET /api/branches?q=PATTERN`,
or MCP `list_branches`, each with the number of files the branch holds.
A pattern without glob characters matches any name that contains it,
ignoring case. The web UI shows **BRANCH** and **CHANGED** boxes, which
suggest names as you type (`*`, every branch, first), when the server has
a branch layout.

## How the branch folders stay current

The base is watched like any root (when `watch = true`). The branch root
is not: a watch on every one of hundreds of thousands of folders would
exhaust the operating system's watch limit. Instead, while `watch` is on,
the server checks the branch folders every `rescan_secs` (0 turns this off) and indexes the
files that were added, changed or removed since the last check, by size
and modification time, the way a restart does. A change in a branch folder
is searchable within `rescan_secs` plus the time a check takes.

A check sees each branch folder as it is at that moment. A branch written
file by file can be caught half written, and a file caught while it is
being written is indexed as far as it got; the next check picks up the
rest (it has a new size or modification time). The first
check is one interval after the startup build or load finishes.

Measured on the stand-in below (50,000 branch folders, 513,000 files,
391,000 folders, 4 vCPUs): a check took 16 s of one core whether or not
anything had changed, and picked up a changed file in that time. At the
default of 300 s that is about 5% of one core. A check costs about 31 µs
per branch file, so with millions of branch files raise `rescan_secs`
(3.3 million files would take about 100 s a check, a third of a core at
300 s). Searches are answered while a check runs.

## Cost

Branch files are indexed as text only unless `symbols = true`: no
definitions, references or imports, and no branch file is ever an import
target, so the base's import graph never points into a branch. Text
search, `file:`, `lang:` and the branch filters work on branch files as
on any other.

Measured on a public stand-in (a base of 302,000 files from Linux, LLVM,
Rust and Kubernetes, and 50,000 branch folders holding 513,000 whole
files): building both as text only took 111 s on 4 vCPUs at a peak of
4.0 GB, the index was 1.39 GB, and searches took under 140 ms where `rg`
over the same folders took 28 s.

## Known limitations

- **A branch cannot delete a file.** A file missing from a branch folder
  is a file the branch did not change, so `branch:X` shows the base's
  copy of a file X deleted.
- **Files directly in the branch root** belong to no branch. Only
  `-changed:NAME` alone (every file but NAME's) finds them; the default and
  `branch:` leave them out.
- **`-branch:` is text**, not an operator; use `-changed:`.
- **Symbols on branch files** need `symbols = true`. Without it, a
  symbol or reference search under `branch:X` does not find definitions
  in the files X changed (the base's copies are left out of X's view).
- **`deps:` and `rdeps:`** follow the base's import graph and never
  reach branch files that are text only.
- **A half-written branch** is searched as it was at the last check
  (see above).
