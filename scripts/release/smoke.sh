#!/usr/bin/env bash
# Smoke-test release binaries: start the server on a public tree, wait for
# the build, and check what a user would check first.
#
#   scripts/release/smoke.sh BIN_DIR CORPUS [IMAGE]
#
# BIN_DIR holds fast_code_search_server and fcs (an unpacked release
# archive). CORPUS is a folder to index (tokio in CI). With IMAGE (for
# example debian:11) the server runs inside that container image, with the
# binaries and the corpus mounted at the same paths, so a release binary is
# tried on an older distribution than the runner's. Everything else (curl,
# jq, rg) runs on the host.
#
# Checks, in order:
#   1. both binaries print the version in Cargo.toml (or $EXPECT_VERSION);
#   2. the server becomes ready and finishes indexing within 5 minutes;
#   3. GET /api/check?all=true reports no problem;
#   4. for a few words, the server's total equals `rg -F -i` line counts
#      on the same tree (the words are chosen to avoid hidden files, which
#      fcs indexes and rg skips);
#   5. `fcs search` against the running server finds the first word.
#
# Exits non-zero on the first failed check, after printing the server log.
set -euo pipefail

BIN_DIR=$(cd "$1" && pwd)
CORPUS=$(cd "$2" && pwd)
IMAGE=${3:-}
WORDS=${SMOKE_WORDS:-"JoinHandle spawn_blocking Semaphore"}
PORT=${SMOKE_PORT:-38411}
WORK=$(mktemp -d)
LOG="$WORK/server.log"
SERVER_PID=""
CONTAINER=""

cleanup() {
    if [ -n "$CONTAINER" ]; then
        docker rm -f "$CONTAINER" >/dev/null 2>&1 || true
    fi
    if [ -n "$SERVER_PID" ]; then
        kill "$SERVER_PID" 2>/dev/null || true
        wait "$SERVER_PID" 2>/dev/null || true
    fi
}
trap cleanup EXIT

fail() {
    echo "::error title=Release smoke${IMAGE:+ ($IMAGE)}::$*"
    echo "--- server log (last 40 lines) ---"
    tail -40 "$LOG" 2>/dev/null || true
    exit 1
}

# The command that runs a binary, natively or in the image.
run() {
    if [ -n "$IMAGE" ]; then
        docker run --rm --network host -v "$BIN_DIR:$BIN_DIR:ro" "$IMAGE" "$@"
    else
        "$@"
    fi
}

expected=${EXPECT_VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)}
expected=${expected#v}
for bin in fast_code_search_server fcs; do
    out=$(run "$BIN_DIR/$bin" --version 2>&1) || fail "$bin --version failed: $out"
    case "$out" in
        *" $expected"*) echo "ok: $out" ;;
        *) fail "$bin --version printed '$out', expected $expected" ;;
    esac
done

cat >"$WORK/config.toml" <<EOF
[server]
enable_grpc = false
web_address = "127.0.0.1:$PORT"

[indexer]
paths = ["$CORPUS"]
index_path = "$WORK/index.bin"
watch = false
EOF

if [ -n "$IMAGE" ]; then
    CONTAINER=$(docker run -d --network host \
        -v "$BIN_DIR:$BIN_DIR:ro" -v "$CORPUS:$CORPUS:ro" -v "$WORK:$WORK" \
        "$IMAGE" "$BIN_DIR/fast_code_search_server" --config "$WORK/config.toml")
    (docker logs -f "$CONTAINER" >"$LOG" 2>&1 &)
else
    "$BIN_DIR/fast_code_search_server" --config "$WORK/config.toml" >"$LOG" 2>&1 &
    SERVER_PID=$!
fi

base="http://127.0.0.1:$PORT"
deadline=$((SECONDS + 300))
until [ "$(curl -s "$base/api/status" | jq -r '.is_indexing' 2>/dev/null)" = "false" ]; do
    [ $SECONDS -lt $deadline ] || fail "not ready and indexed within 5 minutes"
    if [ -n "$SERVER_PID" ] && ! kill -0 "$SERVER_PID" 2>/dev/null; then
        fail "the server exited"
    fi
    if [ -n "$CONTAINER" ] && [ "$(docker inspect -f '{{.State.Running}}' "$CONTAINER")" != "true" ]; then
        fail "the server exited"
    fi
    sleep 1
done
files=$(curl -s "$base/api/status" | jq -r '.num_files')
echo "ok: indexed $files files"

check=$(curl -s "$base/api/check?all=true&examples=0")
problems=$(echo "$check" | jq '[(.invariants // {})[], (.content // {})[], (.discovery // {})[]] | add // 0')
[ "$problems" = "0" ] || fail "/api/check found $problems problems: $check"
echo "ok: /api/check clean ($(echo "$check" | jq -r '.files') files)"

for word in $WORDS; do
    got=$(curl -s -G "$base/api/search" --data-urlencode "q=$word" --data-urlencode "max=10" |
        jq -r '.total_matches // "null"')
    want=$(rg --no-config -F -i -c -- "$word" "$CORPUS" | awk -F: '{s += $NF} END {print s + 0}')
    [ "$got" = "$want" ] || fail "'$word': server total $got, rg $want"
    echo "ok: '$word' $got lines, same as rg"
done

first=${WORDS%% *}
out=$(run "$BIN_DIR/fcs" --server "$base" search "$first" 2>&1) || fail "fcs search failed: $out"
# Not `echo | grep -q`: grep stops at the first match, and under pipefail the
# echo it cuts off then counts as a failed search.
grep -qi -- "$first" <<<"$out" || fail "fcs search printed no line with '$first': $out"
echo "ok: fcs search against the server"
echo "release smoke passed${IMAGE:+ on $IMAGE}"
