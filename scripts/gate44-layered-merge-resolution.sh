#!/usr/bin/env bash
# Gate44: layered merge, agent resolution decisions, and durable linear rebase.
set -euo pipefail
ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-$ROOT/out/gate44-layered-merge-resolution}
REPO_BIN=$ROOT/target/debug/agentvfs-repo
mkdir -p "$OUT"
LOG=$OUT/gate44.log
: >"$LOG"
say() { echo "[gate44 $(date +%H:%M:%S)] $*" | tee -a "$LOG"; }

say "RUN rust_semantics"
cargo build -p agentvfs --locked --bin agentvfs-repo >"$OUT/build.log" 2>&1
cargo test -p agentvfs --locked --lib merge::tests >"$OUT/merge.log" 2>&1
cargo test -p agentvfs --locked --test rebase >"$OUT/rebase.log" 2>&1
cargo test -p agentvfs --locked --test authority authority_rebase_resolves_and_publishes_linear_history \
  >"$OUT/authority-rebase.log" 2>&1
say "PASS rust_semantics"

say "RUN python_agent_resolution"
PYTHONDONTWRITEBYTECODE=1 AGENTVFS_REPO_BIN="$REPO_BIN" \
  PYTHONPATH="$ROOT/sdk/python${PYTHONPATH:+:$PYTHONPATH}" \
  python3 -m unittest discover -s "$ROOT/sdk/python/tests" -p 'test_*.py' -v \
  >"$OUT/python.log" 2>&1 || {
  tail -80 "$OUT/python.log" | while read -r line; do say "  | $line"; done
  say "GATE44_FAIL python_agent_resolution"
  exit 1
}
say "PASS python_agent_resolution"
say "SCOPE: strict JSON object merging, text/binary conflict metadata, agent merge/report/rebase decisions,"
say "SCOPE: binary selection/regeneration, durable linear single-parent rebase, CAS, retention, restart and GC."
say "SCOPE: no generic binary semantic merge, LLM quality claim, merge-commit rebase, or shared-history rewrite by default."
say "GATE44_PASS (2 checks)"
