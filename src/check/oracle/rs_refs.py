"""rust-analyzer's answer to "where is each function, method and type
used?", for the reference oracle (examples/ref_oracle.rs).

    (cd CRATE && rust-analyzer lsif .) > crate.lsif
    python3 src/check/oracle/rs_refs.py crate.lsif CRATE > rs-refs.json

rust-analyzer resolves every name in the crate (macro expansions too) and
writes, for each symbol, its definitions and references as LSIF. A use
counts when its symbol is defined in a file under CRATE as a function or
method (`fn`), a struct, enum, union, trait or type alias: the kinds fcs
records as definitions. Uses on `use` lines are left out (fcs does not
record imports). Output, the same shape as py_refs.py: {"files": [...],
"refs": [{file, line, column, name, kind}], "unresolved": []}, absolute
paths, 0-based line, byte column (LSIF counts UTF-16 units).
"""

import json
import os
import re
import sys
from urllib.parse import unquote, urlparse

KINDS = {
    "fn": "function",
    "struct": "struct",
    "enum": "enum",
    "union": "union",
    "trait": "trait",
    "type": "type",
}
# The first line of a hover's signature: `pub(crate) unsafe fn name`, ...
SIGNATURE = re.compile(
    r"^(?:pub(?:\([^)]*\))?\s+)?(?:default\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?"
    r"(?:extern\s+\"[^\"]*\"\s+)?(fn|struct|enum|union|trait|type)\b"
)
USE = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?use\b")


def kind_of(hover):
    """The definition kind from a hover's last Rust code block."""
    value = (hover or {}).get("contents", {})
    value = value.get("value", "") if isinstance(value, dict) else ""
    blocks = re.findall(r"```rust\n(.*?)```", value, re.S)
    if not blocks:
        return None
    for line in blocks[-1].splitlines():
        m = SIGNATURE.match(line.strip())
        if m:
            return KINDS[m.group(1)]
        if line.strip():
            return None
    return None


def byte_column(text, utf16):
    """The byte offset of UTF-16 offset `utf16` in `text`."""
    units = 0
    for i, ch in enumerate(text):
        if units >= utf16:
            return len(text[:i].encode())
        units += 2 if ord(ch) > 0xFFFF else 1
    return len(text.encode())


def use_lines(lines):
    """Lines inside `use` declarations (which can span lines)."""
    out, inside = set(), False
    for i, line in enumerate(lines):
        if inside or USE.match(line):
            out.add(i)
            inside = not line.rstrip().endswith(";")
    return out


def main():
    lsif, root = sys.argv[1], os.path.realpath(sys.argv[2])
    docs, ranges, range_doc, nxt = {}, {}, {}, {}
    hover_of, hover = {}, {}
    def_of, ref_of = {}, {}
    items = {}
    with open(lsif) as f:
        for line in f:
            v = json.loads(line)
            label = v["label"]
            if v["type"] == "vertex":
                if label == "document":
                    docs[v["id"]] = os.path.realpath(unquote(urlparse(v["uri"]).path))
                elif label == "range":
                    ranges[v["id"]] = (v["start"]["line"], v["start"]["character"])
                elif label == "hoverResult":
                    hover[v["id"]] = v["result"]
                continue
            if label == "contains":
                for r in v["inVs"]:
                    range_doc[r] = v["outV"]
            elif label == "next":
                nxt[v["outV"]] = v["inV"]
            elif label == "textDocument/hover":
                hover_of[v["outV"]] = v["inV"]
            elif label == "textDocument/definition":
                def_of[v["outV"]] = v["inV"]
            elif label == "textDocument/references":
                ref_of[v["outV"]] = v["inV"]
            elif label == "item":
                items.setdefault(v["outV"], []).append(v)

    def under(path):
        return path == root or path.startswith(root + os.sep)

    files = sorted(p for p in docs.values() if under(p) and p.endswith(".rs"))
    sources = {}

    def lines_of(path):
        if path not in sources:
            with open(path, encoding="utf-8", errors="replace") as fh:
                text = fh.read().split("\n")
            sources[path] = (text, use_lines(text))
        return sources[path]

    refs, seen = [], set()
    for rs, defres in def_of.items():
        defs = [r for e in items.get(defres, []) for r in e["inVs"]]
        if not defs or not all(under(docs.get(range_doc.get(r), "")) for r in defs):
            continue
        kind = kind_of(hover.get(hover_of.get(rs)))
        if kind is None:
            continue
        def_pos = {(range_doc.get(r), ranges[r]) for r in defs}
        for e in items.get(ref_of.get(rs), []):
            if e.get("property") != "references":
                continue
            for r in e["inVs"]:
                doc = range_doc.get(r)
                path = docs.get(doc)
                if not path or not under(path) or (doc, ranges[r]) in def_pos:
                    continue
                line, char = ranges[r]
                text, uses = lines_of(path)
                if line in uses or line >= len(text):
                    continue
                col = byte_column(text[line], char)
                m = re.match(r"r#|[A-Za-z_][A-Za-z0-9_]*", text[line].encode()[col:].decode(errors="replace"))
                if not m:
                    continue
                name = m.group(0)
                if name == "r#":
                    continue
                if (path, line, col) in seen:
                    continue
                seen.add((path, line, col))
                refs.append({"file": path, "line": line, "column": col, "name": name, "kind": kind})
    refs.sort(key=lambda r: (r["file"], r["line"], r["column"]))
    json.dump({"files": files, "refs": refs, "unresolved": []}, sys.stdout)


if __name__ == "__main__":
    main()
