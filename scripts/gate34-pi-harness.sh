#!/usr/bin/env bash
# gate34: existing Pi harness on the agentvfs-repo authority, with legacy
# fallback preserved. Real sidecar + extension modules, plus an optional
# vendored AgentSession/faux-provider cell. No external LLM is required.

set -u -o pipefail
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="${OUT:-$REPO/out/gate34-pi-harness}"
mkdir -p "$OUT"
LOG="$OUT/gate34.log"
: > "$LOG"

say() { echo "[gate34 $(date +%H:%M:%S)] $*" | tee -a "$LOG"; }
pass=0
fail=0
run_cell() {
  local cell=$1
  shift
  say "RUN $cell: $*"
  if (cd "$REPO" && "$@") >"$OUT/$cell.log" 2>&1; then
    pass=$((pass + 1))
    say "PASS $cell"
    grep -E "^test result:|^ℹ (tests|pass|fail)|^Ran [0-9]+ tests?|^OK$" "$OUT/$cell.log" | while read -r line; do
      say "  $line"
    done
  else
    fail=$((fail + 1))
    say "GATE34_FAIL $cell (see $OUT/$cell.log)"
    tail -30 "$OUT/$cell.log" | while read -r line; do say "  | $line"; done
  fi
}

if [[ ! -x "$REPO/target/debug/agentvfs-repo" ]]; then
  say "GATE34_FAIL missing executable target/debug/agentvfs-repo; build the workspace first"
  exit 1
fi

run_cell rust_authority cargo test -p agentvfs --locked --test authority --test authority_process
run_cell pi_node_syntax bash -c 'for file in extensions/pi/src/*.ts extensions/pi/tests/*.ts; do node --experimental-strip-types --check "$file" || exit 1; done'
run_cell pi_repo_backend env \
  AGENTVFS_REPO_BIN="$REPO/target/debug/agentvfs-repo" \
  npm test --prefix extensions/pi

say "SCOPE: Pi /tree rewind + undo, nonempty-directory bootstrap, watch,"
say "SCOPE: fan-in/continue, custom resolution, and kill -9/restart. Faux-provider"
say "SCOPE: AgentSessions only; no external LLM, network, live merge-back, or scale claim."

if (( fail > 0 )); then
  say "GATE34_FAIL ($fail checks)"
  exit 1
fi
say "GATE34_PASS ($pass checks)"
