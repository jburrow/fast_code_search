# Scale scoreboard

The other benchmarks time the engine. This one runs the real server
binary, starts and stops it, searches it over HTTP from several threads the
way people do, and changes the files under it the way branch switches,
formatters and builds do. Every scenario reports the same numbers, and a
number over its target fails the run.

```sh
cargo build --release --bins --example scoreboard
target/release/examples/scoreboard --dir /tmp/fcs-score --files 200000 \
    --targets benches/scoreboard/targets.toml --markdown score.md --json score.json
```

`--scenarios branch-switch,overflow` runs some of them, `--stream-seconds`
sets the stream's length (600 by default). The tree is generated under
`--dir`, 1,000 files to a folder, and reused by later runs
(`examples/support/load_tree.rs`). It is shaped like the
real corpus of `scripts/bench/ab.sh --corpus real` (Linux, LLVM, Rust,
Kubernetes; 304,688 files): sizes spread like real files, with a median of 2 KB and a few over
1 MB; 55% of the files in languages fcs extracts symbols from (C, C++,
Rust, Go, Python) and the rest IR, assembly, YAML and text; and contents
tuned so that indexing costs, per megabyte, about what the real corpus
costs. Until 2026-10-25 it was small Python files that all looked alike,
which indexed several times faster than real code and hid the costs below.

`--shape deep` lays the same files out like a large monorepo instead:
ten to a folder, eight folder levels below the root, with a `.gitignore`
every 1,024 leaf folders. 200,000 files make about 26,000 folders (the
real corpus has about 29,000). On 20,000 files locally (2026-12-14, 4
cores) the deep and flat trees measured within noise of each other: ready
after a cold build 6.8 s deep against 7.0 s flat, fresh after a branch
switch 2.6 s against 3.1 s, stream p99 488 ms against 454 ms.

The report holds numbers only: no paths, queries or file contents. That
makes a run on a private tree safe to share. The server's log and any
diagnostic captures stay in `--dir`.

## Scenarios

Each scenario starts the server on its own: from scratch for `cold-build`,
from the saved index for the rest. Searches start at once and go on until
the end. The changes start once the restart's own check of the tree has
finished (see [Known gaps](#known-gaps)).

| Scenario | What it does |
|---|---|
| `cold-build` | Start with no saved index; search while it builds. |
| `warm-restart` | Start from the saved index; search while it loads and checks the tree. |
| `branch-switch` | Rewrite one file in five at once (40,000 at 200,000 files). |
| `stream` | Change 200 files a second for ten minutes: rewrites, plus a new file and a removed one every 100 ms. |
| `slow-mix` | Eight searchers, plus a regex that reads every file every 3 s, while 50 files a second change for two minutes. |
| `save-under-load` | 500 files a second for two minutes, with the index saved every 5,000 applied changes. |
| `overflow` | Rewrite half the files at once: more changed files than the watcher's queue holds (65,536), so it rescans the tree. |

The searchers cycle through cheap and expensive queries (`task_17_`,
`return value`, `revision`, `default_\w+\(\)`, `task_\d+_amber`,
`helpers.default_cobalt`) with a page of 50, as the web UI asks.

## What is reported

| Number | Meaning | Target |
|---|---|---|
| `turned_away` | Searches answered 503 ("index is being updated") | 0 |
| `refused`, `errors` | No connection after the server first answered; any other failure | 0 |
| `incomplete` | Answered while the index was still being built or checked (the answer says so) | reported |
| `p50_ms`, `p99_ms`, `max_ms` | Search time of text and regex searches as the client sees it, HTTP included. A p99 target is checked only on 100 searches or more (fewer, and the 99th percentile is the slowest one); the start-up scenarios keep searching until they have 100 of each kind, at most two minutes past ready | per scenario |
| `symbol_p50_ms`, `symbol_p99_ms`, `symbol_max_ms` | The same for symbol and reference searches, which the searchers mix in; p99 on 100 searches or more | p99 per scenario |
| `latency_samples`, `symbol_samples` | How many searches of each kind the percentiles rest on | reported |
| `listen_secs`, `ready_secs` | From start until the server answers anything, and until `/api/ready` | per scenario |
| `fresh_secs` | From the last change until the index matches the disk: nothing pending, and 100 of the changed files checked against the disk with `/api/status?paths=` | per scenario |
| `not_settled` | The index never matched the disk within `--settle-seconds` | 0 |
| `max_pending` | The largest backlog the server reported (sampled every second; the JSON has the curve) | reported |
| `rescans` | "The watched paths will be rescanned" in the server log | reported |
| `peak_anon_mb` | The server's own peak memory: resident anonymous pages (heap, stacks), sampled every 500 ms (Linux `RssAnon`) | per scenario |
| `peak_rss_mb`, `cpu_secs` | The server process's peak resident memory, including the mapped index file's page cache, and CPU time (Linux) | reported |
| `memory_mb` | The index's [estimated heap by structure](../how-it-works/memory.md#where-it-goes) at the end of the scenario, largest first, so a memory change names the part that grew | reported |
| `captures`, `stall_captures` | [Diagnostic captures](../guides/diagnostic-captures.md) written; the second leaves out `slow_search`, which an overloaded CPU alone can cause | stalls 0 |
| `crashes` | The server exited before it was told to stop | 0 |
| `check_problems` | What `GET /api/check?all=true` finds once the index has settled: invariants, every file's content, the file set against a fresh walk | 0 |

The zero targets hold at any size. The others are in
`benches/scoreboard/targets.toml`, set at 1.3 times the worse of two runs
(memory: 1.15 times), rounded up to 10 ms, 10 MB or the next whole
second, and apply only to runs with the same number of files. They are
today's numbers, not goals, and are re-baselined when a speed-up lands,
so that they can still fail.

The memory targets apply to `peak_anon_mb`, not to `peak_rss_mb`. Since
v0.20.0 a loaded index reads its posting lists from the mapped index
file. Those pages count in RSS, but they are the kernel's file cache: the
kernel shares them and drops them under memory pressure, and how many are
resident depends on what was read recently, not on what the server holds.
The targets bound the server's own memory (the Own memory column below).

## Measured

200,000 files of the realistic tree on a GitHub 4 vCPU Linux runner:
nightly "Scale scoreboard" run 49058265501, attempt 1 (2026-12-13 02:48
UTC) and attempt 2 (08:42 UTC), both on commit d531108. Each cell is
attempt 1 / attempt 2. These two runs are behind the targets.

| Scenario | p50 | p99 | Max | Symbol p99 | Ready | Fresh after | Max pending | Own memory |
|---|---|---|---|---|---|---|---|---|
| cold-build | 156 / 197 ms | 434 / 633 ms | 0.55 / 1.20 s | 277 / 481 ms | 93 / 128 s | – | – | 930 / 911 MB |
| warm-restart | 257 / 326 ms | 570 / 724 ms | 585 / 793 ms | 419 / 721 ms | 0.5 / 0.5 s | – | – | 812 / 589 MB |
| branch-switch | 373 / 487 ms | 0.81 / 1.74 s | 0.97 / 2.18 s | 464 / 896 ms | – | 31.6 / 36.2 s | 40,000 | 1,111 / 1,005 MB |
| stream | 288 / 371 ms | 718 / 883 ms | 1.07 / 1.25 s | 455 / 585 ms | – | 1.3 / 1.4 s | 1,406 / 1,478 | 963 / 912 MB |
| slow-mix | 449 / 579 ms | 2.64 / 2.78 s | 4.22 / 4.07 s | 1.34 / 1.52 s | – | 0.9 / 1.6 s | 366 / 409 | 1,039 / 1,016 MB |
| save-under-load | 297 / 393 ms | 0.82 / 1.17 s | 1.07 / 1.65 s | 457 / 585 ms | – | 1.7 / 6.0 s | 4,711 / 7,173 | 1,015 / 1,019 MB |
| overflow | 426 / 548 ms | 1.06 / 1.27 s | 2.07 / 1.52 s | 568 / 819 ms | – | 126 / 132 s | 98,486 / 127,682 | 1,984 / 2,206 MB |

In every scenario of both runs: no search turned away, refused or failed,
no crash, no stall capture, and the check found nothing. `overflow`
rescanned the tree once in each run, as it is meant to. The same code
moved by up to 2x between the two runs on the same kind of runner
(branch-switch p99, save-under-load fresh), which is why the targets take
the worse run.

The deep tree (`--shape deep`, job "Deep tree", a five-minute stream) on
the same runners: nightly run 49449944616 (2026-12-15, commit 675770d) /
run 49704243066 (2026-12-16, commit 262f928). These two runs are behind
`benches/scoreboard/targets-deep.toml`, set the same way, except for the
branch-switch targets below.

| Scenario | p50 | p99 | Max | Symbol p99 | Ready | Fresh after | Max pending | Own memory |
|---|---|---|---|---|---|---|---|---|
| cold-build | 249 / 195 ms | 833 / 554 ms | 1.51 / 1.05 s | 549 / 321 ms | 177 / 98 s | – | – | 966 / 973 MB |
| warm-restart | 359 / 314 ms | 1.09 / 1.11 s | 1.21 / 1.25 s | 368 / 277 ms | 1.0 / 0.9 s | – | – | 587 / 595 MB |
| branch-switch | 622 / 439 ms | 1.40 / 1.17 s | 1.52 / 1.20 s | 690 / 431 ms | – | 115 / 30 s | 79,930 / 40,001 | 1,445 / 1,086 MB |
| stream | 455 / 349 ms | 1.08 / 0.78 s | 1.40 / 1.14 s | 553 / 532 ms | – | 2.1 / 2.1 s | 1,762 / 1,117 | 1,014 / 971 MB |

The first night was a slow one for the runner: the flat job's searches
were 20-45% slower than the night before, and a same-machine A/B of the
two commits showed no difference (#317). Its branch switch also
overflowed the change queue and rescanned once, which is why it was
fresh after 115 s against 30 s the next night. It did so again on
2026-12-17 (run 49961902116: fresh after 70 s, own memory 1,678 MB, over
the 1,670 MB target, issue #326). The queue then counted every event, two
or more for each rewritten file, so 40,000 files could fill its 65,536
places; it now holds one change per waiting file. The scoreboard prints
the server's "will be rescanned" lines into the job log, which says
whether the server's queue or the OS's lost the events. On 2026-12-19
(run 50433542130) it said the OS's: the deep switch still rescanned, once,
fresh after 54 s with 1,016 MB. The OS queue (16,384 events by
default) also carried every open and every close after a write, which
the watcher ignored: a save cost four events instead
of two, and each file the server opened to index cost one more. It now
asks only for the events it uses. On a 4-core VM with 16 busy threads, a
40,000-file rewrite of the deep tree lost events in 6 of 6 runs before
and in 0 of 6 after (and 0 of 16 on 2 cores, against 7 of 16 before).

The next three nights had no rescan: runs 50956877796, 51231103279 and
51494291447 (2026-12-22 to 24) were fresh after 46.7, 47.2 and 25.3 s with
1,095, 1,066 and 1,097 MB. The branch switch's `fresh_secs` (62 s, was
150) and `peak_anon_mb` (1,270 MB, was 1,670) come from those, and
`rescans = 0` fails the night on any rescan, as a quick one can stay
within both. The other targets are unchanged.

The second of those nights failed on symbol p99 (815 ms after a restart,
919 ms in the branch switch, #348). A server that had loaded a saved
index rebuilt its symbol name dictionary while holding every search
back, about 0.75 s each time. With that fixed (#349), the third night
measured 149 and 507 ms.

Apart from that, the deep tree measures close to the flat one; nothing
was turned away, refused or failed, nothing crashed and the check found nothing.

On 2026-10-25 (commit d943516, a 4 vCPU, 16 GB VM) the same scenarios
measured: cold build ready in 618 s, branch switch fresh in 169 s,
overflow fresh in 496 s, search p99 2.5 to 4.7 s and p50 1 to 2.5 s,
and 1.2 to 2.6 GB of memory.

## What it found

- **Indexing throughput was the bottleneck (October 2026).** With
  realistic files the watcher applied about 200 to 300 files a second on
  four CPUs. A 40,000
  file branch switch takes about 2.5 minutes to catch up, and rewriting
  half the tree takes over 8 minutes, long enough for the `backlog`
  capture to fire (changes pending for 300 s without draining). That
  failure was a bug report, not a target to loosen. The sharded index
  build and the later speed-ups fixed it: by December the branch switch
  caught up in about 35 s and the 100,000 file rewrite in about 130 s.
- **`fcs check --live` was cut off at 30 s.** On a 200,000 file index
  the full check takes longer than the server's request timeout, so it
  answered 504 and the scoreboard counted check problems in four
  scenarios. `/api/check` is no longer cut off at the request timeout.

- **A 4–5 s stall after every restart.** An index loaded from disk keeps
  its unresolved imports but not the files' import lists. At the end of
  the restart's check, each of those imports got one last try, all at once
  and under the write lock: 368,000 imports at 200,000 files, 4 to 5 s
  during which every search waited. They are now tried in the same short
  steps as the rest of the import graph (about 250 ms each), and the
  slowest search after a restart fell from 4.0 s to under 1 s.
- **A `backlog` capture under a steady stream.** The capture fired when
  changes had been pending for 300 s without a break, which a steady
  stream of edits always causes, however well the watcher keeps up. It now
  fires only when the watcher could not have applied what is pending in
  the last 10 s.
- **`lock_wait` counted the holding back.** A search holds back for a
  waiting install step by design (up to 2 s, see
  [Incremental updates](../how-it-works/incremental.md#holding-back-as-long-as-a-search-runs)),
  and that alone could pass the 2 s threshold. The capture now counts only
  the time a writer kept the search out.

## Known gaps

- **Two runs behind each target.** The same code moves by up to 2x
  between nightly runs, so a target set from two runs can still be
  crossed by noise; when that happens, the failure gets an issue with
  the measured rate (see [CLAUDE.md](https://github.com/jburrow/fast_code_search/blob/main/CLAUDE.md)),
  not a looser target. The nightly's own table is in its job summary and
  in a `Scoreboard` annotation on the run (readable through the checks
  API).
- The overflow scenario's `backlog` capture (issue #205) has not
  happened on a nightly run since 30 October 2026, after the indexing
  speed-ups; its zero target holds.

- **After a restart, answers say the index is incomplete for a while.**
  Loading takes 2 to 3 s at 200,000 files. After that the server walks
  the tree to find files that changed while it was down, which took
  between 4 and 30 s here depending on the search load. Until the walk
  ends, every answer carries the `indexing` note, although only files
  changed since the last run can be missing (`incomplete` in
  `warm-restart`).
- **Changes during the restart's check.** When a large change lands while
  the restart's own check still runs, the check's steps and the watcher's
  steps take turns. A search can then wait for one of each: 2.4 s was seen
  once, with 100,000 files rewritten 3 s after a restart. The scenarios
  wait for the check to finish before they change files, so this case is
  not covered by a target yet.
- **Lost events under a stream.** One of three ten-minute streams lost
  events once, about 280 s in: the kernel's inotify queue
  (`fs.inotify.max_queued_events`, 16,384 by default) overflowed. The
  watcher rescanned the tree and the index matched the disk again within
  about 15 s, with nothing missing. The cause of the sudden burst is not
  known yet. `rescans` is reported, not a target.
- **Only Linux reports memory and CPU.** On other systems those columns
  are empty.

## Where it runs

- **Nightly on GitHub** (workflow "Scale scoreboard"): 200,000 files with
  the full ten-minute stream, against the targets. The table goes to the
  job summary, and the JSON and server logs are kept as an artifact.
- **Nightly, deep tree** (job "Deep tree"): the same 200,000 files with
  `--shape deep`, scenarios cold build, warm restart, branch switch and a
  five-minute stream, against `benches/scoreboard/targets-deep.toml`.
  The time and memory targets come from its first two nightly runs
  (above).
- **On pull requests** that touch locking, watching, saving, the web
  server or limits: 50,000 files with a two-minute stream. The zero
  targets apply; the time and memory targets are only for 200,000 files.
  A 200,000 file nightly takes about 30 minutes on the realistic tree.
- **Before a release, on a large machine**: a million files (`--files
  1000000`), or your own tree with a sanitised report. The time and memory
  targets apply only to 200,000 files, so such a run checks the zero
  targets and records its numbers for comparison with the previous release.
