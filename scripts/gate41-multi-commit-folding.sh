#!/usr/bin/env bash
# Gate41: verified AVC3 capture and multi-commit operation folding on real workloads.
set -euo pipefail
ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-$ROOT/out/gate41-multi-commit-folding}
REPO_BIN=$ROOT/target/debug/agentvfs-repo
NYDUSD=$ROOT/target/debug/nydusd
FC=$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker
P0=${P0:-/tmp/p0}
mkdir -p "$OUT"
LOG=$OUT/gate41.log
: >"$LOG"
: >"$OUT/adapters.log"
say() { echo "[gate41 $(date +%H:%M:%S)] $*" | tee -a "$LOG"; }

[[ -c /dev/kvm && -r /dev/kvm && -w /dev/kvm ]] || {
  say "GATE41_SKIP reason=/dev/kvm-missing-or-not-rw"
  exit 2
}
for required in "$P0/vmlinuz" "$P0/boot.rafs" "$P0/irfs2/bin/busybox" "$P0/irfs2/lib/modules/virtiofs.ko"; do
  [[ -e $required ]] || {
    say "GATE41_SKIP reason=missing-fixture $required"
    exit 2
  }
done

say "RUN build_and_rust_semantics"
cargo build -p agentvfs --locked --bin agentvfs-repo >"$OUT/build-repo.log" 2>&1
cargo build -p nydusd --locked >"$OUT/build-nydusd.log" 2>&1
cargo test -p agentvfs --locked --lib merge::tests >"$OUT/rust-merge.log" 2>&1 || {
  tail -60 "$OUT/rust-merge.log" | while read -r line; do say "  | $line"; done
  say "GATE41_FAIL rust_merge"
  exit 1
}
cargo test -p agentvfs --locked --test authority show_exposes_edit_operations_for_read_only_inspection \
  >"$OUT/rust-authority.log" 2>&1 || {
  tail -40 "$OUT/rust-authority.log" | while read -r line; do say "  | $line"; done
  say "GATE41_FAIL rust_authority"
  exit 1
}
say "PASS build_and_rust_semantics"

say "RUN adapter_regressions"
for test in test_converter.py test_trace_merge.py test_collaboration_replay.py \
            test_collaboration_matrix.py test_collaboration_mixed.py test_folding_evidence.py; do
  PYTHONDONTWRITEBYTECODE=1 AGENTVFS_REPO_BIN="$REPO_BIN" \
    python3 "$ROOT/benchmarks/trajectory-gen/$test" >>"$OUT/adapters.log" 2>&1 || {
    tail -50 "$OUT/adapters.log" | while read -r line; do say "  | $line"; done
    say "GATE41_FAIL adapter_regressions test=$test"
    exit 1
  }
done
say "PASS adapter_regressions"

INSTANCES=(django__django-14855 astropy__astropy-14096)
say "RUN real_operation_matrix instances=${INSTANCES[*]}"
PYTHONDONTWRITEBYTECODE=1 AGENTVFS_REPO_BIN="$REPO_BIN" \
  python3 "$ROOT/benchmarks/trajectory-gen/collaboration_matrix.py" \
    --instances "${INSTANCES[@]}" --out-dir "$OUT/matrix" \
    >"$OUT/operation-matrix.log" 2>&1 || {
  tail -60 "$OUT/operation-matrix.log" | while read -r line; do say "  | $line"; done
  say "GATE41_FAIL real_operation_matrix"
  exit 1
}
say "PASS real_operation_matrix"

say "RUN folding_evidence"
PYTHONDONTWRITEBYTECODE=1 python3 "$ROOT/benchmarks/trajectory-gen/folding_evidence.py" \
  --matrix-dir "$OUT/matrix" --instances "${INSTANCES[@]}" \
  >"$OUT/folding-evidence.log" 2>&1 || {
  tail -60 "$OUT/folding-evidence.log" | while read -r line; do say "  | $line"; done
  say "GATE41_FAIL folding_evidence"
  exit 1
}
say "PASS folding_evidence"

say "RUN mixed_regression"
PYTHONDONTWRITEBYTECODE=1 python3 "$ROOT/benchmarks/trajectory-gen/collaboration_mixed.py" \
  --instance django__django-14404 --out-dir "$OUT/mixed" \
  --fixture "$P0" --nydusd "$NYDUSD" --firecracker "$FC" \
  >"$OUT/mixed.log" 2>&1 || {
  tail -60 "$OUT/mixed.log" | while read -r line; do say "  | $line"; done
  say "GATE41_FAIL mixed_regression"
  exit 1
}
say "PASS mixed_regression"
say "SCOPE: verified real Pi AVC3 capture and Rust multi-commit folding;"
say "SCOPE: no live model, natural multi-agent trace, or unmeasured merge-rate claim."
say "GATE41_PASS (5 checks)"
