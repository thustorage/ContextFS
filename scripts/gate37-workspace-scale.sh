#!/usr/bin/env bash
# gate37: lazy cold workspaces, low-lock harvest, control-plane quotas, and
# 10/32/100-workspace correctness/scale evidence. No VM, tenant security, hard
# RSS limit, or environment-independent performance claim.

set -u -o pipefail
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="${OUT:-$REPO/out/gate37-workspace-scale}"
mkdir -p "$OUT"
LOG="$OUT/gate37.log"
: > "$LOG"

say() { echo "[gate37 $(date +%H:%M:%S)] $*" | tee -a "$LOG"; }
pass=0
fail=0
run_cell() {
  local cell=$1
  shift
  say "RUN $cell: $*"
  if (cd "$REPO" && "$@") >"$OUT/$cell.log" 2>&1; then
    pass=$((pass + 1))
    say "PASS $cell"
    grep -E "^test result:|^Ran [0-9]+ tests?|^OK$|^\{\"workspace_scale|^\{\"harvest_fairness" "$OUT/$cell.log" | while read -r line; do
      say "  $line"
    done
  else
    fail=$((fail + 1))
    say "GATE37_FAIL $cell (see $OUT/$cell.log)"
    tail -35 "$OUT/$cell.log" | while read -r line; do say "  | $line"; done
  fi
}

if [[ ! -x "$REPO/target/debug/agentvfs-repo" ]]; then
  say "GATE37_FAIL missing executable target/debug/agentvfs-repo; build the workspace first"
  exit 1
fi

run_cell resource_limits cargo test -p agentvfs --locked --lib resource::tests
run_cell lazy_workspace cargo test -p agentvfs --locked --lib lazy_ --test workspace --test host_workspace
run_cell authority_regression cargo test -p agentvfs --locked --test fan_in --test authority --test authority_process
run_cell scale_dogfood env \
  AGENTVFS_REPO_BIN="$REPO/target/debug/agentvfs-repo" \
  AGENTVFS_SCALE_ENFORCE_BUDGET=1 \
  PYTHONPATH="$REPO/sdk/python${PYTHONPATH:+:$PYTHONPATH}" \
  python3 -m unittest scale_dogfood.ScaleDogfood -v

say "SCOPE: 10/32/100 workspaces, clean+conflicted fan-in, watch/restart/GC,"
say "SCOPE: lazy cold-state loading, low-lock harvest, and would_block backpressure."
say "SCOPE: no VM, multi-tenant security, hard RSS limit, or universal latency claim."

if (( fail > 0 )); then
  say "GATE37_FAIL ($fail checks)"
  exit 1
fi
say "GATE37_PASS ($pass checks)"
