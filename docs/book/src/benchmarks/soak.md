# Soak

The [scale scoreboard](scoreboard.md) asks how fast the server is and
whether it falls over. The soak asks a different question: if people use
every API for a long time while the code keeps changing, do the answers stay
right? It runs the real server binary for minutes or hours with a steady
load from REST, MCP and gRPC clients and a steady stream of file changes,
in a [branch folder](../guides/branches.md) layout. While it
runs, it checks that each change shows up. At set points it checks the
answers against ripgrep and the index against the disk.

```sh
cargo build --release --bins --example soak
target/release/examples/soak --dir /tmp/fcs-soak --minutes 30 \
    bench-corpus/tokio bench-corpus/django --markdown soak.md --json soak.json
```

The corpus folders are copied into `--dir/tree` once, and the editor
changes the copy. The server watches it (`[indexer] watch = true`), and it
saves after every `--save-after-updates` changes (2,000 by default). The
copy is the base of a branch layout whose branch root, `--dir/branches`,
holds `--branches` fixed branch folders (3 by default; 0 turns the layout
off): `static-1` and so on, each a copy of up to 12 base files with a new
first line, so every line after it moves down one. The server rescans the
branch root every `--branch-rescan-secs` (2). gRPC shares the web port
(`[server] single_port = true`). Its
`[search] max_page_size` and `[mcp] max_limit` are raised to 50,000 so
that each steady search is one page. Offset paging is only stable while
the index stands still, so a walk over several pages could not be held to
one answer while files change.

## What runs at the same time

| Part | What it does |
|---|---|
| Clients (`--clients`, 8) | Call a weighted mix of APIs and time each call. REST: `/api/search` as text, as a common word (`self`, `return`, `test`, `the`), as regex, symbols and references, plus `/api/symbols` and `/api/file`, and a search walked page by page to its last hit. MCP over HTTP: `search_code` in every mode, `read_file` and `index_status`. gRPC `Search` as text, regex and symbols. The import graph: `/api/dependencies`, `/api/dependents` and `/api/graph/neighborhood` for files with imports or importers, MCP `file_dependencies` and `dependency_overview`. Branch folders: `branch:static-N` searches through REST and MCP, `/api/branches` and MCP `list_branches`. Any answer other than 200 is an error. A 429 "busy" is counted on its own. A page walk must not list a hit twice and must end where `total_matches` says, unless the index changed during the walk (or `/api/status` could not say when it last changed, because the server was applying changes at that moment): offset paging is only stable while the index stands still (see [How matching compares](../reference/matching.md)), so those walks are counted apart and do not fail the run. The settle walks run with the editor paused, and there any repeat fails. |
| Editor (`--edits-per-sec`, 5) | Appends a comment to an existing `.rs` or `.py` file, half the time in one append and half by renaming a whole new copy over the file (as many editors save). Creates a file under `_soak/` that defines a function, renames or deletes one of those, or renames or deletes a whole `_soak/` folder. Every `--burst-every` seconds (60) it adds `--burst-files` files (100) in one new folder at once, as a checkout or an unpacked archive does. One change in ten (with branches) is to a branch folder of its own (`dyn-N`): a new one holding canary copies of three base files, a canary appended to one of its files, the folder renamed, or the folder removed; it keeps at most 24 such folders (at the cap, a new one is a removal instead), so the tree stays about the same size however long the run. Every change carries a unique made-up word, called a canary. The editor never changes a line that was there at the start, nor a `static-` branch. |
| Canary checker | Waits until every API agrees on each change, and records how long that took. REST text search must find the canary in exactly the file it is in now: after a rename, at the new path and not the old one; after a delete, nowhere. For a canary that is a function name, REST and MCP symbol search must say the same. A branch canary is searched with `changed:*` (a search without a branch filter covers the base only): it must be in exactly its branch file, under the new name after a rename, and nowhere after a removal. A canary not agreed on after `--max-canary-secs` (30) is late. The report lists each late canary with the file it should be in, what each API listed at the deadline, and whether they agreed later (and after how long), a later change to the same file replaced it first, or they never did. A canary whose file is renamed again before the first rename showed is replaced by the new one (counted in the report). |
| Steady checker | Asks searches whose answer cannot change while the editor runs, because the editor never touches an original line and writes nothing they match: the seven words and five regexes of the settle; five words under `branch:static-N` for each fixed branch; seven symbol and five reference searches; and the dependencies and dependents of up to 12 files with imports or importers (the editor never changes an import). Each search is asked as one page, through REST, MCP and gRPC in turn, the whole run long, while files change; the graph answers through REST. The word and regex answers must equal `rg` over the tree before the first change, and a `branch:` answer must equal `rg` over the files the branches guide says that view covers (the branch's own files, and the base's at every path it does not hold); the symbol, reference and graph answers must equal the server's own first answer (there is no outside oracle for those). Any other answer is a difference. This is what catches a hit that drops out while its file, or a file near it, is being re-indexed. |
| Sampler | Every 5 seconds: the server's `RssAnon`, the files in its index, the changes it has not applied yet, and the latency of the calls made since the last sample. The report gives the file count at the start and the end, so a memory or latency trend can be told apart from a tree that grew. |

Halfway between settle points, `GET /api/check?all=true` runs while the
editor keeps changing files. Under changes it takes longer than when idle
(about 13 to 16 s against 2 to 3 s on tokio + Django), because it checks
again whatever is still pending, but it must still find no problem.

Every `--settle-every` minutes (5), and once more at the end, the editor
pauses while the clients keep going. Once `/api/status` reports nothing
pending twice in a row, seven words and five regexes are each walked to
their last hit through REST. Each result is compared line by line with
`rg -F -i` (or `rg -i` for a regex) over the same tree. Then the first
page (20 hits, in order) of 31 searches is compared with a fresh
in-process build of the same disk: the settle's words and regexes, the
common words, the symbol and reference searches of the mix, and four
aimed at the editor's own files (`soakcanary` as text and as symbols,
`u32`, and references to `soak_shared`, which every new file calls; new
files go under `_soak/src/`, `_soak/tests/` and `_soak/misc/`, whose
ranking differs). The server's index got where it is through the
watcher; its order must be the one a restart would give. A first page
that moves while the fresh index is built is asked again before it is
judged. Then `GET /api/check?all=true` must find no problem.

Around every check, the REST text search p95 while it ran is compared with
the p95 in as long a time (at least 30 s) just before it. `/api/check` has
threads of its own, so searches must not slow down: more than 3 times the
p95 before, plus 25 ms, fails the run. This gate was tried against the old
behaviour (the check back on the search threads, as in 0.25.0): text p95
went from 28 ms to 191 and 344 ms during the two settle checks, and the
run failed. With the check's own threads it stays at 28 to 32 ms.

The run fails (exit 1) on any error, a late canary, a steady search that
answered differently, a difference from `rg`, a check problem, searches
slowed by a check, or a crash. The memory slope (least squares over the
second half of the run, in MB per hour) is reported but not judged. Memory
grows while caches warm up, so a short run's slope means little. On a long
run, a slope that keeps climbing is the thing to look at.

## Profiles

| Profile | Where | Settings | Why |
|---|---|---|---|
| Short | Workflow "Scale scoreboard", job "Soak": nightly and on pull requests that touch locking, watching or the web API | tokio + Django (7,656 files), 4 clients, 5 edits a second; 4 minutes on pull requests, 20 nightly; settles every 1.5 and 5 minutes | Catches a wrong answer, a lost change or an error under load before release. |
| Long | By hand, on a developer machine | `--minutes 480 --clients 8 --edits-per-sec 5 --settle-every 30`, the same corpora or a bigger one | Memory that keeps growing, slowdowns that build up over hours, and the effect of many saves. |

## With gRPC, the graph and branch folders

Measured 2026-12-14, cloud VM with 4 cores, tokio + Django, 4 minutes, 4
clients, 5 edits a second, 3 fixed branches rescanned every 2 s, seeds 1
and 2: about 100,000 calls each with 0 errors; 59 steady searches asked
about 940 times (546 REST, 195 MCP, 195 gRPC) with 0 differences; about
2,500 canaries each, base and branch, none late; 0 differences from `rg`
at every settle.

The first runs found that every gRPC call on the shared port took about
40 ms longer than the same search over REST (p50 43 ms against 5 ms): the
web port did not set `TCP_NODELAY`, so HTTP/2's small frames waited for
Nagle's algorithm and the client's delayed acknowledgement. With it set,
gRPC text search p50 is 6.4 ms and symbols 4.0 ms.

The check-latency gate failed in 2 of 17 local runs of this mix (a check
during which text p95 went from about 30 ms to 257 and 260 ms). Searches
of 200 to 300 ms happen all through a run, not only during checks, and
the new mix's checks are short (4 to 6 s), so a cluster of them in one
check moves its p95. Issue
[#310](https://github.com/jburrow/fast_code_search/issues/310) tracks it,
to be fixed at the root (where those searches spend their time), not by
loosening the gate.

## First run

Measured 2026-12-12, cloud VM with 4 cores, tokio + Django, 3 minutes, 4
clients, 5 edits a second, settles at 80 s and at the end:

- About 70,000 calls with 0 errors and 0 "busy".
- p99 latency: 70 ms for a common word, 55 ms for MCP text, 44 ms for regex,
  28 ms for symbols and 13 ms for `index_status`.
- 773 canaries, each seen in a median of 0.48 s (max 1.54 s), none late.
- Both settles: nothing pending within 1 s, 12 searches with 0 differences
  from `rg`, and `/api/check` clean in 3.3 s. Client p99 during the check
  was 73 ms, the same as without it.

A 30-minute run the same day (seed 30, settles every 10 minutes, with
other builds running on the same 4 cores, so its latencies are high):
about 488,000 calls and 0 errors. 8,098 canaries showed up with a median
of 0.48 s (max 1.92 s), and none were late. All three settles found 0
differences from `rg` and a clean check. Memory went from 176 to 241 MB
(max 254 MB), and grew by 79 MB/hour over the second half. One page walk
listed a hit twice while files were changing. That run is what led to
counting such walks apart and documenting the limitation.

## Three hours on a laptop (2026-12-16)

Main at `20295a8` (with #316's ranking check), the same laptop and mix
as on 2026-12-14, settles every 15 minutes, 182 minutes: about 960,000
calls with 0 errors and 0 "busy", 0 differences from `rg` and 0 first
pages ranked differently from a fresh build at all 11 settles, every
check clean (11 at settles, 11 while files changed), 0 differences in
the steady searches over REST, MCP and gRPC, and memory flat (371 MB at
the start, 366 MB at the end, +4 MB an hour over the second half).

It **failed on 2 late canaries out of 110,715**: two files the editor
made 11 seconds apart, at about 9,600 s, while a 100-file burst was
being applied, were not found within 30 seconds. Both files were deleted
later in the run, so the tree could not say more, and the report then
gave only their words. The report now says what each API listed at the
deadline and whether the canary showed later. Runs here to reproduce it
did not: 25 minutes at 50 edits a second with a burst every 20 s
(95,428 canaries), and 25 minutes at 20 edits a second pinned to 2
cores (49,317 canaries), none late. Issue
[#324](https://github.com/jburrow/fast_code_search/issues/324) tracks
it.

Searches on the laptop were much slower than on 2026-12-14 (REST text
median 49.6 ms against about 8 ms; about a tenth of the calls). The
same soak run here against the 2026-12-14 server (`ad46256`) and
today's, one after the other, measured the same (REST text median 8.0
and 8.3 ms, MCP 9.4 and 9.8 ms), so the difference was the laptop, not
the code.

## Three hours on a laptop (2026-12-14)

Main at `ad46256` (with #300, #302, #309), a 4-core / 8-thread laptop,
tokio + Django, 8 clients, 5 edits a second, settles every 30 minutes,
saves every 2,000 changes, 180 minutes: about 10 million calls with 0
errors and 0 "busy", 118,694 canaries with none late, 41,070 steady
searches over REST, MCP and gRPC with 0 differences, 0 differences from
`rg` at all six settles, and every check clean. `index_status` stayed at
0.4 to 0.6 ms (median, first against last 15 minutes; 1.1 to 3.5 ms
before #300).

Two trends led to fixes:

- **Memory rose by about 42 MB an hour.** Run here at 50 edits a second,
  the index's own estimate showed the import tables growing from 37 to
  65 MB in 3 minutes while the file count stayed the same: a file indexed
  again parked its unresolved imports again without dropping the old
  entries, and a deleted file stayed in the import key map. With the fix
  they stay at 3.4 MB, and resident memory levelled off at about 260 MB
  for the last 15 minutes of a 20-minute run at that rate (it had kept
  climbing to 340 MB).
- **MCP search slowed (median text 8.5 to 11.9 ms), REST did not.** The
  editor's own branch folders were made more often than removed, so the
  tree gained about 2,000 files in 3 hours, and MCP search also matches
  every file's path. The editor now caps them (above). At 50 edits a
  second with the cap, the file count stayed at about 6,450 and MCP and
  REST search stayed level.

The faster run also found `/api/check` reporting a file as changed when
it had been edited again during the check's second look; the check now
looks again while such a file keeps changing on disk.

## Known gaps

- Rank order is compared with a fresh build only at settle points, with
  the editor paused, not while files change. The editor never changes an
  import, so importer counts move only through new and deleted files;
  `tests/rank_snapshot.rs` changes imports on purpose.
- The settle compares only REST text and regex searches with `rg`. Symbol
  and reference answers under change are checked by
  `src/symbols/search_parity.rs` (watch history) and the canaries, not
  here.
- gRPC is asked text, regex and symbol searches, not references or
  paging. `tests/frontend_parity.rs` and `tests/contract_walk.rs` check
  that it gives the same answers.
- Graph answers are compared with the server's own first answer, not an
  outside oracle; the graph oracles (`graph-oracle.yml`) check them
  against grimp, the TypeScript compiler and rustc.
- Branch folders hold copies of whole base files; the fixed ones never
  change, the editor's own ones are checked by canaries only.
- The editor touches `.rs` and `.py` files only, never changes ignore
  files, and never edits or deletes an original line (that is what keeps
  the steady answers fixed). Edits that change existing lines, and
  branch switches, are covered by the scoreboard's `branch-switch`
  scenario, `tests/lifecycle_model.rs` and `tests/branch_oracle.rs`.
