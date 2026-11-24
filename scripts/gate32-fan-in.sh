#!/usr/bin/env bash
# gate32: durable multi-source fan-in and remote-tracking ref lifecycle.
# Rust-only; no VMM/KVM, network distribution, watch subscription, SDK,
# 100-workspace scale, or performance claim is made by this gate.

set -u -o pipefail
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="${OUT:-$REPO/out/gate32-fan-in}"
mkdir -p "$OUT"
LOG="$OUT/gate32.log"
: > "$LOG"

say() { echo "[gate32 $(date +%H:%M:%S)] $*" | tee -a "$LOG"; }
pass=0
fail=0
run_cargo() {
  local cell=$1
  shift
  say "RUN $cell: cargo test -p agentvfs --locked $*"
  if (cd "$REPO" && cargo test -p agentvfs --locked "$@") >"$OUT/$cell.log" 2>&1; then
    pass=$((pass + 1))
    say "PASS $cell"
    grep -E "^test result:" "$OUT/$cell.log" | while read -r line; do
      say "  $line"
    done
  else
    fail=$((fail + 1))
    say "GATE32_FAIL $cell (see $OUT/$cell.log)"
    tail -20 "$OUT/$cell.log" | while read -r line; do say "  | $line"; done
  fi
}

run_cargo full_suite
run_cargo fan_in_storage --lib fan_in
run_cargo fan_in_semantics --test fan_in
run_cargo fan_in_authority --test authority
run_cargo fan_in_process --test authority_process fan_in_partial_success_remote_lifecycle_and_restart

say "SCOPE: deterministic pairwise fan-in, durable reports/recovery, partial"
say "SCOPE: success, expected-old remote prune, GC roots, and real CLI processes."
say "SCOPE: no watch/SDK/network/scale/performance or running-guest merge-back."

if (( fail > 0 )); then
  say "GATE32_FAIL ($fail checks)"
  exit 1
fi
say "GATE32_PASS ($pass checks)"
