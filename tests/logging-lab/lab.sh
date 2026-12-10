#!/bin/bash
# Compares the logs of two builds of the servers on one scenario.
#   lab.sh [BEFORE_REV]     default BEFORE_REV: 1b824525 (the guide, no code change)
# "after" is the working tree. Writes out/report.md.
set -eu
LAB=$(cd "$(dirname "$0")" && pwd); ROOT=$(git -C "$LAB" rev-parse --show-toplevel)
REV=${1:-1b824525}; OUT=$LAB/out; mkdir -p "$OUT"
BINS=(-p hardy-bpa-server -p hardy-tcpclv4-server)

echo "== building before ($REV)"
if [ "$(cat "$OUT/before.rev" 2>/dev/null)" != "$REV" ]; then
  rm -rf "$OUT/before-src"; mkdir -p "$OUT/before-src"
  git -C "$ROOT" archive "$REV" | tar -x -C "$OUT/before-src"
  echo "$REV" > "$OUT/before.rev"
fi
(cd "$OUT/before-src" && CARGO_TARGET_DIR=$OUT/before-target cargo build -q --locked "${BINS[@]}")
echo "== building after (working tree)"
(cd "$ROOT" && cargo build -q --locked "${BINS[@]}" && cargo build -q --locked -p hardy-tools --bin bp)

BP=$ROOT/target/debug/bp
echo "== running before"; "$LAB/scenario.sh" "$OUT/before-target/debug" "$BP" "$OUT/before" > /dev/null
echo "== running after";  "$LAB/scenario.sh" "$ROOT/target/debug" "$BP" "$OUT/after" > /dev/null
echo "== report"; python3 -I "$LAB/report.py" "$OUT" "$OUT/before-src" "$ROOT"
echo "report: $OUT/report.md"
