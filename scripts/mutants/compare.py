#!/usr/bin/env python3
"""Compare a cargo-mutants run with the list of accepted missed mutants.

    scripts/mutants/compare.py mutants.out benches/mutants/branches.txt \
        [--partial] [--summary FILE]

A missed mutant is a code change no test noticed. Each one must be in the
list (one per line, `file: description`, no line numbers, `#` comments
allowed). Fails (exit 1) on a missed mutant that is not listed, and,
unless --partial (a sharded run that did not try every mutant), on a
listed mutant that is now caught or no longer exists: take it off the list.
"""
import argparse
import re
import sys
from collections import Counter
from pathlib import Path


def key(line: str) -> str:
    # "src/a.rs:147:13: delete ! in f" -> "src/a.rs: delete ! in f"
    return re.sub(r"^([^:]+):\d+:\d+:", r"\1:", line.strip())


def read(path: Path) -> Counter:
    if not path.exists():
        return Counter()
    lines = (l.split("#", 1)[0].strip() for l in path.read_text().splitlines())
    return Counter(key(l) for l in lines if l)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("out", type=Path)
    ap.add_argument("accepted", type=Path)
    ap.add_argument("--partial", action="store_true")
    ap.add_argument("--summary", type=Path)
    a = ap.parse_args()

    missed = read(a.out / "missed.txt")
    caught = read(a.out / "caught.txt")
    timeout = read(a.out / "timeout.txt")
    unviable = read(a.out / "unviable.txt")
    accepted = read(a.accepted)

    new = missed - accepted
    gone = Counter() if a.partial else accepted - missed

    lines = [
        f"## Mutants: {a.accepted.stem}",
        "",
        f"{sum(caught.values())} caught, {sum(timeout.values())} timed out (caught), "
        f"{sum(missed.values())} missed ({sum((missed & accepted).values())} accepted), "
        f"{sum(unviable.values())} did not build.",
        "",
    ]
    if new:
        lines.append(f"**{sum(new.values())} new missed mutants**: add a test that catches each, "
                     f"or list it in `{a.accepted}` with a comment if it cannot change behaviour:")
        lines += [f"- `{m}`" for m in sorted(new.elements())]
        lines.append("")
    if gone:
        lines.append(f"**{sum(gone.values())} listed mutants are now caught or gone**: "
                     f"take them off `{a.accepted}`:")
        lines += [f"- `{m}`" for m in sorted(gone.elements())]
        lines.append("")
    text = "\n".join(lines)
    print(text)
    if a.summary:
        with a.summary.open("a") as f:
            f.write(text + "\n")
    for m in sorted(new.elements()):
        print(f"::error title=Missed mutant::{m}")
    for m in sorted(gone.elements()):
        print(f"::error title=Accepted mutant now caught::{m}")
    return 1 if new or gone else 0


if __name__ == "__main__":
    sys.exit(main())
