#!/usr/bin/env bash
# gate33: resumable head watch, structured commit metadata, and SDK dogfood.
# No network protocol, scale, or performance claim. Running-guest merge-back
# evidence is separate: scripts/gate35-live-merge-back.sh.

set -u -o pipefail
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="${OUT:-$REPO/out/gate33-watch}"
mkdir -p "$OUT"
LOG="$OUT/gate33.log"
: > "$LOG"

say() { echo "[gate33 $(date +%H:%M:%S)] $*" | tee -a "$LOG"; }
pass=0
fail=0
run_cell() {
  local cell=$1
  shift
  say "RUN $cell: $*"
  if (cd "$REPO" && "$@") >"$OUT/$cell.log" 2>&1; then
    pass=$((pass + 1))
    say "PASS $cell"
    grep -E "^test result:|^Ran [0-9]+ tests?|^OK$" "$OUT/$cell.log" | while read -r line; do
      say "  $line"
    done
  else
    fail=$((fail + 1))
    say "GATE33_FAIL $cell (see $OUT/$cell.log)"
    tail -25 "$OUT/$cell.log" | while read -r line; do say "  | $line"; done
  fi
}

if [[ ! -x "$REPO/target/debug/agentvfs-repo" ]]; then
  say "GATE33_FAIL missing executable target/debug/agentvfs-repo; build the workspace first"
  exit 1
fi

run_cell full_suite cargo test -p agentvfs --locked
run_cell watch_semantics cargo test -p agentvfs --locked --test authority watch_
run_cell commit_metadata cargo test -p agentvfs --locked --test commit_metadata
run_cell python_sdk env \
  AGENTVFS_REPO_BIN="$REPO/target/debug/agentvfs-repo" \
  PYTHONPATH="$REPO/sdk/python${PYTHONPATH:+:$PYTHONPATH}" \
  python3 -m unittest discover -s sdk/python/tests -v

say "SCOPE: long-poll watch with reconnect resync, AVC1/AVC2 metadata,"
say "SCOPE: and three independent SDK agent processes + authority restart."
say "SCOPE: no network, scale, or performance claim; live merge-back is gate35."

if (( fail > 0 )); then
  say "GATE33_FAIL ($fail checks)"
  exit 1
fi
say "GATE33_PASS ($pass checks)"
