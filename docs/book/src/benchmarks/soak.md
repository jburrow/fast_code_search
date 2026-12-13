# Soak

The [scale scoreboard](scoreboard.md) asks how fast the server is and
whether it falls over. The soak asks a different question: if people use
every API for a long time while the code keeps changing, do the answers stay
right? It runs the real server binary for minutes or hours with a steady
load from REST and MCP clients and a steady stream of file changes. While it
runs, it checks that each change shows up. At set points it checks the
answers against ripgrep and the index against the disk.

```sh
cargo build --release --bins --example soak
target/release/examples/soak --dir /tmp/fcs-soak --minutes 30 \
    bench-corpus/tokio bench-corpus/django --markdown soak.md --json soak.json
```

The corpus folders are copied into `--dir/tree` once, and the editor
changes the copy. The server watches it (`[indexer] watch = true`), and it
saves after every `--save-after-updates` changes (2,000 by default). Its
`[search] max_page_size` and `[mcp] max_limit` are raised to 50,000 so
that each steady search is one page. Offset paging is only stable while
the index stands still, so a walk over several pages could not be held to
one answer while files change.

## What runs at the same time

| Part | What it does |
|---|---|
| Clients (`--clients`, 8) | Call a weighted mix of APIs and time each call. REST: `/api/search` as text, as a common word (`self`, `return`, `test`, `the`), as regex, symbols and references, plus `/api/symbols` and `/api/file`, and a search walked page by page to its last hit. MCP over HTTP: `search_code` in every mode, `read_file` and `index_status`. Any answer other than 200 is an error. A 429 "busy" is counted on its own. A page walk must not list a hit twice and must end where `total_matches` says, unless the index changed during the walk (or `/api/status` could not say when it last changed, because the server was applying changes at that moment): offset paging is only stable while the index stands still (see [How matching compares](../reference/matching.md)), so those walks are counted apart and do not fail the run. The settle walks run with the editor paused, and there any repeat fails. |
| Editor (`--edits-per-sec`, 5) | Appends a comment to an existing `.rs` or `.py` file, half the time in one append and half by renaming a whole new copy over the file (as many editors save). Creates a file under `_soak/` that defines a function, renames or deletes one of those, or renames or deletes a whole `_soak/` folder. Every `--burst-every` seconds (60) it adds `--burst-files` files (100) in one new folder at once, as a checkout or an unpacked archive does. Every change carries a unique made-up word, called a canary. The editor never changes a line that was there at the start. |
| Canary checker | Waits until every API agrees on each change, and records how long that took. REST text search must find the canary in exactly the file it is in now: after a rename, at the new path and not the old one; after a delete, nowhere. For a canary that is a function name, REST and MCP symbol search must say the same. A canary not agreed on after `--max-canary-secs` (30) is late. A canary whose file is renamed again before the first rename showed is replaced by the new one (counted in the report). |
| Steady checker | Asks 24 searches whose answer cannot change while the editor runs, because the editor never touches an original line and writes nothing they match: the seven words and five regexes of the settle, plus seven symbol and five reference searches. Each is asked as one page, through REST and MCP in turn, the whole run long, while files change. The word and regex answers must equal `rg` over the tree before the first change; the symbol and reference answers must equal the server's own first answer (there is no outside oracle for those). Any other answer is a difference. This is what catches a hit that drops out while its file, or a file near it, is being re-indexed. |
| Sampler | Every 5 seconds: the server's `RssAnon`, the changes it has not applied yet, and the latency of the calls made since the last sample. |

Halfway between settle points, `GET /api/check?all=true` runs while the
editor keeps changing files. Under changes it takes longer than when idle
(about 13 to 16 s against 2 to 3 s on tokio + Django), because it checks
again whatever is still pending, but it must still find no problem.

Every `--settle-every` minutes (5), and once more at the end, the editor
pauses while the clients keep going. Once `/api/status` reports nothing
pending twice in a row, seven words and five regexes are each walked to
their last hit through REST. Each result is compared line by line with
`rg -F -i` (or `rg -i` for a regex) over the same tree. Then
`GET /api/check?all=true` must find no problem.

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

## Known gaps

- The settle compares only REST text and regex searches with `rg`. Symbol
  and reference answers under change are checked by
  `src/symbols/search_parity.rs` (watch history) and the canaries, not
  here.
- gRPC is not part of the load. `tests/frontend_parity.rs` and
  `tests/contract_walk.rs` check that it gives the same answers.
- The editor touches `.rs` and `.py` files only, never changes ignore
  files, and never edits or deletes an original line (that is what keeps
  the steady answers fixed). Edits that change existing lines, and
  branch switches, are covered by the scoreboard's `branch-switch`
  scenario, `tests/lifecycle_model.rs` and `tests/branch_oracle.rs`.
