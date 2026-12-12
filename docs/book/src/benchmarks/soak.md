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
saves after every `--save-after-updates` changes (2,000 by default).

## What runs at the same time

| Part | What it does |
|---|---|
| Clients (`--clients`, 8) | Call a weighted mix of APIs and time each call. REST: `/api/search` as text, as a common word (`self`, `return`, `test`, `the`), as regex, symbols and references, plus `/api/symbols` and `/api/file`, and a search walked page by page to its last hit. MCP over HTTP: `search_code` in every mode, `read_file` and `index_status`. Any answer other than 200 is an error. A 429 "busy" is counted on its own. A page walk must not list a hit twice and must end where `total_matches` says, unless the index changed during the walk: offset paging is only stable while the index stands still (see [How matching compares](../reference/matching.md)), so those walks are counted apart and do not fail the run. The settle walks run with the editor paused, and there any repeat fails. |
| Editor (`--edits-per-sec`, 5) | Appends a line to an existing `.rs` or `.py` file, creates a new file under `_soak/`, or deletes or renames a file it created. Every change carries a unique made-up word, called a canary. |
| Canary checker | Searches for each canary until it shows up, or until it is gone after a delete, and records how long that took. A canary that has not shown up after `--max-canary-secs` (30) is late. |
| Sampler | Every 5 seconds: the server's `RssAnon`, the changes it has not applied yet, and the latency of the calls made since the last sample. |

Every `--settle-every` minutes (5), and once more at the end, the editor
pauses while the clients keep going. Once `/api/status` reports nothing
pending twice in a row, seven words and five regexes are each walked to
their last hit through REST. Each result is compared line by line with
`rg -F -i` (or `rg -i` for a regex) over the same tree. Then
`GET /api/check?all=true` must find no problem. The report also gives the
client p99 while the check ran: `/api/check` has its own threads, so
searches should not slow down while it runs.

The run fails (exit 1) on any error, a late canary, a difference from
`rg`, a check problem or a crash. The memory slope (least squares over the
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
- The editor touches `.rs` and `.py` files only, and never changes ignore
  files or swaps whole folders. Branch switches are covered by the
  scoreboard's `branch-switch` scenario and by `tests/lifecycle_model.rs`.
