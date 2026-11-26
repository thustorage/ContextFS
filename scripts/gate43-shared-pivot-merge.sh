#!/usr/bin/env bash
# Gate43: shared-pivot final-state three-way merge with and without edit operations.
set -euo pipefail
ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-$ROOT/out/gate43-shared-pivot-merge}
REPO_BIN=$ROOT/target/debug/agentvfs-repo
mkdir -p "$OUT"
LOG=$OUT/gate43.log
: >"$LOG"
: >"$OUT/adapters.log"
say() { echo "[gate43 $(date +%H:%M:%S)] $*" | tee -a "$LOG"; }

say "RUN build_and_semantics"
cargo build -p agentvfs --locked --bin agentvfs-repo >"$OUT/build.log" 2>&1
cargo test -p agentvfs --locked --lib merge::tests >"$OUT/rust-merge.log" 2>&1 || {
  tail -60 "$OUT/rust-merge.log" | while read -r line; do say "  | $line"; done
  say "GATE43_FAIL rust_merge"
  exit 1
}
cargo test -p agentvfs --locked --test authority show_exposes_edit_operations_for_read_only_inspection \
  >"$OUT/rust-authority.log" 2>&1 || {
  tail -40 "$OUT/rust-authority.log" | while read -r line; do say "  | $line"; done
  say "GATE43_FAIL rust_authority"
  exit 1
}
say "PASS build_and_semantics"

say "RUN adapter_regressions"
for test in test_converter.py test_trace_merge.py test_collaboration_replay.py \
            test_collaboration_matrix.py test_collaboration_mixed.py test_folding_evidence.py \
            test_operation_merge_eval.py test_operation_merge_matrix.py; do
  PYTHONDONTWRITEBYTECODE=1 AGENTVFS_REPO_BIN="$REPO_BIN" \
    python3 "$ROOT/benchmarks/trajectory-gen/$test" >>"$OUT/adapters.log" 2>&1 || {
    tail -60 "$OUT/adapters.log" | while read -r line; do say "  | $line"; done
    say "GATE43_FAIL adapter_regressions test=$test"
    exit 1
  }
done
say "PASS adapter_regressions"

say "RUN shared_pivot_final_state_evaluation"
PYTHONDONTWRITEBYTECODE=1 AGENTVFS_REPO_BIN="$REPO_BIN" \
  python3 "$ROOT/benchmarks/trajectory-gen/operation_merge_matrix.py" \
    --out-dir "$OUT" >"$OUT/evaluation.log" 2>&1 || {
  tail -60 "$OUT/evaluation.log" | while read -r line; do say "  | $line"; done
  say "GATE43_FAIL shared_pivot_final_state_evaluation"
  exit 1
}
say "PASS shared_pivot_final_state_evaluation"
say "SCOPE: one shared pivot commit; identical merge bases and final trees in both arms;"
say "SCOPE: no multi-commit folding, live model, or natural multi-agent trace claim."
say "GATE43_PASS (3 checks)"
