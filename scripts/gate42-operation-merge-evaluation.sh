#!/usr/bin/env bash
# Gate42: independent real operation-chain folding versus direct-only baseline.
set -euo pipefail
ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-$ROOT/out/gate42-operation-merge-evaluation}
REPO_BIN=$ROOT/target/debug/agentvfs-repo
mkdir -p "$OUT"
LOG=$OUT/gate42.log
: >"$LOG"
: >"$OUT/adapters.log"
say() { echo "[gate42 $(date +%H:%M:%S)] $*" | tee -a "$LOG"; }

say "RUN build_and_semantics"
cargo build -p agentvfs --locked --bin agentvfs-repo >"$OUT/build.log" 2>&1
cargo test -p agentvfs --locked --lib merge::tests >"$OUT/rust-merge.log" 2>&1 || {
  tail -60 "$OUT/rust-merge.log" | while read -r line; do say "  | $line"; done
  say "GATE42_FAIL rust_merge"
  exit 1
}
cargo test -p agentvfs --locked --test authority show_exposes_edit_operations_for_read_only_inspection \
  >"$OUT/rust-authority.log" 2>&1 || {
  tail -40 "$OUT/rust-authority.log" | while read -r line; do say "  | $line"; done
  say "GATE42_FAIL rust_authority"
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
    say "GATE42_FAIL adapter_regressions test=$test"
    exit 1
  }
done
say "PASS adapter_regressions"

say "RUN independent_real_operation_evaluation"
PYTHONDONTWRITEBYTECODE=1 AGENTVFS_REPO_BIN="$REPO_BIN" \
  python3 "$ROOT/benchmarks/trajectory-gen/operation_merge_matrix.py" \
    --out-dir "$OUT" >"$OUT/evaluation.log" 2>&1 || {
  tail -60 "$OUT/evaluation.log" | while read -r line; do say "  | $line"; done
  say "GATE42_FAIL independent_real_operation_evaluation"
  exit 1
}
say "PASS independent_real_operation_evaluation"
say "SCOPE: independent real alternative operations with folded and direct-only histories;"
say "SCOPE: no live model, natural multi-agent trace, or unmeasured merge-rate claim."
say "GATE42_PASS (3 checks)"
