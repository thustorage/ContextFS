#!/usr/bin/env bash
# Gate45: real recorded merge, agent resolution, binary regeneration, and rebase.
set -euo pipefail
ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-$ROOT/out/gate45-layered-workload}
REPO_BIN=$ROOT/target/debug/agentvfs-repo
mkdir -p "$OUT"
LOG=$OUT/gate45.log
: >"$LOG"
: >"$OUT/adapters.log"
say() { echo "[gate45 $(date +%H:%M:%S)] $*" | tee -a "$LOG"; }

say "RUN build_and_semantics"
cargo build -p agentvfs --locked --bin agentvfs-repo >"$OUT/build.log" 2>&1
cargo test -p agentvfs --locked --lib merge::tests >"$OUT/merge.log" 2>&1
cargo test -p agentvfs --locked --test rebase >"$OUT/rebase.log" 2>&1
cargo test -p agentvfs --locked --test authority authority_rebase_resolves_and_publishes_linear_history \
  >"$OUT/authority-rebase.log" 2>&1
say "PASS build_and_semantics"

say "RUN adapter_regressions"
for test in test_operation_merge_eval.py test_operation_merge_matrix.py test_layered_workload_eval.py; do
  PYTHONDONTWRITEBYTECODE=1 AGENTVFS_REPO_BIN="$REPO_BIN" \
    python3 "$ROOT/benchmarks/trajectory-gen/$test" >>"$OUT/adapters.log" 2>&1 || {
    tail -60 "$OUT/adapters.log" | while read -r line; do say "  | $line"; done
    say "GATE45_FAIL adapter_regressions test=$test"
    exit 1
  }
done
PYTHONDONTWRITEBYTECODE=1 AGENTVFS_REPO_BIN="$REPO_BIN" \
  PYTHONPATH="$ROOT/sdk/python${PYTHONPATH:+:$PYTHONPATH}" \
  python3 "$ROOT/sdk/python/resolver_dogfood.py" -v >>"$OUT/adapters.log" 2>&1 || {
  tail -60 "$OUT/adapters.log" | while read -r line; do say "  | $line"; done
  say "GATE45_FAIL resolver_dogfood"
  exit 1
}
say "PASS adapter_regressions"

say "RUN real_layered_workload"
PYTHONDONTWRITEBYTECODE=1 AGENTVFS_REPO_BIN="$REPO_BIN" \
  python3 "$ROOT/benchmarks/trajectory-gen/layered_workload_eval.py" \
    --instance django__django-14404 --out-dir "$OUT" >"$OUT/evaluation.log" 2>&1 || {
  tail -80 "$OUT/evaluation.log" | while read -r line; do say "  | $line"; done
  say "GATE45_FAIL real_layered_workload"
  exit 1
}
say "PASS real_layered_workload"
say "SCOPE: real recorded text merge/rebase and deterministic binary regeneration from real Python source;"
say "SCOPE: JSON unsupported in this corpus; derived single-agent topology, no live model or natural multi-agent claim."
say "GATE45_PASS (3 checks)"
