#!/usr/bin/env bash
# gate36: workspace-backed custom resolutions and resumable integration.
# Real SDK/agent/coordinator processes, no LLM, scale, or performance claim.

set -u -o pipefail
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="${OUT:-$REPO/out/gate36-collaboration-loop}"
mkdir -p "$OUT"
LOG="$OUT/gate36.log"
: > "$LOG"

say() { echo "[gate36 $(date +%H:%M:%S)] $*" | tee -a "$LOG"; }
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
    say "GATE36_FAIL $cell (see $OUT/$cell.log)"
    tail -30 "$OUT/$cell.log" | while read -r line; do say "  | $line"; done
  fi
}

if [[ ! -x "$REPO/target/debug/agentvfs-repo" ]]; then
  say "GATE36_FAIL missing executable target/debug/agentvfs-repo; build the workspace first"
  exit 1
fi

run_cell fan_in_continue cargo test -p agentvfs --locked --test fan_in
run_cell custom_resolution_authority cargo test -p agentvfs --locked --test authority --test authority_process
run_cell python_unit env \
  PYTHONPATH="$REPO/sdk/python${PYTHONPATH:+:$PYTHONPATH}" \
  python3 -m unittest discover -s sdk/python/tests -p 'test_c*.py' -v
run_cell python_p145 env \
  AGENTVFS_REPO_BIN="$REPO/target/debug/agentvfs-repo" \
  PYTHONPATH="$REPO/sdk/python${PYTHONPATH:+:$PYTHONPATH}" \
  python3 -m unittest coordinator_dogfood.CoordinatorDogfood -v
run_cell python_regression env \
  AGENTVFS_REPO_BIN="$REPO/target/debug/agentvfs-repo" \
  PYTHONPATH="$REPO/sdk/python${PYTHONPATH:+:$PYTHONPATH}" \
  python3 sdk/python/dogfood.py -v

say "SCOPE: custom blob/tree resolutions, resolution-preserving fan-in continue,"
say "SCOPE: authority and coordinator kill -9 recovery, exact DAG/content/provenance/GC."
say "SCOPE: no LLM, transparent live-writer handoff, scale, or performance claim."

if (( fail > 0 )); then
  say "GATE36_FAIL ($fail checks)"
  exit 1
fi
say "GATE36_PASS ($pass checks)"
