#!/usr/bin/env bash
# gate30: deployment-independent multi-agent version-control semantics.
# Default coverage is Rust-only and needs no VMM, KVM, or external sandbox.
# Existing VM gates remain separate performance/runtime evidence.

set -u -o pipefail
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="${OUT:-$REPO/out/gate30-repository}"
mkdir -p "$OUT"
LOG="$OUT/gate30.log"
: > "$LOG"

say() { echo "[gate30 $(date +%H:%M:%S)] $*" | tee -a "$LOG"; }
pass=0
fail=0
run_cargo() {
  local cell=$1
  shift
  say "RUN $cell: cargo test -p agentvfs $*"
  if (cd "$REPO" && cargo test -p agentvfs "$@") >"$OUT/$cell.log" 2>&1; then
    pass=$((pass + 1))
    say "PASS $cell"
  else
    fail=$((fail + 1))
    say "GATE30_FAIL $cell (see $OUT/$cell.log)"
  fi
}

run_cargo full_suite
run_cargo deployment_host_only --test deployment host_
run_cargo deployment_sandbox_only --test deployment sandbox_only
run_cargo deployment_mixed --test deployment mixed
run_cargo merge_lifecycle --test control merge_
run_cargo workspace --test workspace
run_cargo inspection --test control inspection_
run_cargo retention --test retention
run_cargo revert --test control revert_
run_cargo restore --test restore
run_cargo host_workspace --test host_workspace
run_cargo closure_transfer --lib transfer::tests::
run_cargo sandbox_fork --test fork
run_cargo tree_delta --test tree_delta
run_cargo durability --test durability
run_cargo crash_recovery --test pack_store crash

if (( fail > 0 )); then
  say "GATE30_FAIL ($fail checks)"
  exit 1
fi
say "GATE30_PASS ($pass checks)"
