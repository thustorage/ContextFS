#!/usr/bin/env bash
# Gate40: representative real-LLM host matrix plus real-effect mixed sandbox cell.
set -euo pipefail
ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-$ROOT/out/gate40-real-workload}
REPO_BIN=$ROOT/target/debug/agentvfs-repo
NYDUSD=$ROOT/target/debug/nydusd
FC=$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker
P0=${P0:-/tmp/p0}
mkdir -p "$OUT"
LOG=$OUT/gate40.log
: >"$LOG"
: >"$OUT/adapters.log"
say() { echo "[gate40 $(date +%H:%M:%S)] $*" | tee -a "$LOG"; }

[[ -c /dev/kvm && -r /dev/kvm && -w /dev/kvm ]] || {
  say "GATE40_SKIP reason=/dev/kvm-missing-or-not-rw"
  exit 2
}
for required in "$P0/vmlinuz" "$P0/boot.rafs" "$P0/irfs2/bin/busybox" "$P0/irfs2/lib/modules/virtiofs.ko"; do
  [[ -e $required ]] || {
    say "GATE40_SKIP reason=missing-fixture $required"
    exit 2
  }
done

say "RUN build_current"
cargo build -p agentvfs --locked --bin agentvfs-repo >"$OUT/build-repo.log" 2>&1
cargo build -p nydusd --locked >"$OUT/build-nydusd.log" 2>&1
if [[ ! -x $FC ]]; then
  FC_DIR=$ROOT/thirdparty/firecracker
  if [[ ! -e $FC_DIR/build/seccomp-shim/libseccomp.so ]]; then
    mkdir -p "$FC_DIR/build/seccomp-shim"
    ln -sf /lib/x86_64-linux-gnu/libseccomp.so.2 "$FC_DIR/build/seccomp-shim/libseccomp.so"
  fi
  (cd "$FC_DIR" && LIBRARY_PATH="$FC_DIR/build/seccomp-shim${LIBRARY_PATH:+:$LIBRARY_PATH}" cargo build) \
    >"$OUT/build-firecracker.log" 2>&1
fi
say "PASS build_current"

say "RUN adapter_regressions"
for test in test_converter.py test_trace_merge.py test_collaboration_replay.py \
            test_collaboration_matrix.py test_collaboration_mixed.py test_folding_evidence.py; do
  PYTHONDONTWRITEBYTECODE=1 AGENTVFS_REPO_BIN="$REPO_BIN" \
    python3 "$ROOT/benchmarks/trajectory-gen/$test" >>"$OUT/adapters.log" 2>&1 || {
    tail -50 "$OUT/adapters.log" | while read -r line; do say "  | $line"; done
    say "GATE40_FAIL adapter_regressions test=$test"
    exit 1
  }
done
say "PASS adapter_regressions"

INSTANCES=(
  django__django-14404
  django__django-14855
  astropy__astropy-14096
  matplotlib__matplotlib-13989
)
say "RUN host_matrix instances=${INSTANCES[*]}"
PYTHONDONTWRITEBYTECODE=1 AGENTVFS_REPO_BIN="$REPO_BIN" \
  python3 "$ROOT/benchmarks/trajectory-gen/collaboration_matrix.py" \
    --instances "${INSTANCES[@]}" --out-dir "$OUT/matrix" \
    >"$OUT/host-matrix.log" 2>&1 || {
  tail -60 "$OUT/host-matrix.log" | while read -r line; do say "  | $line"; done
  say "GATE40_FAIL host_matrix"
  exit 1
}
say "PASS host_matrix"

say "RUN folding_evidence"
PYTHONDONTWRITEBYTECODE=1 python3 "$ROOT/benchmarks/trajectory-gen/folding_evidence.py" \
  --matrix-dir "$OUT/matrix" --instances "${INSTANCES[@]}" \
  >"$OUT/folding-evidence.log" 2>&1 || {
  tail -60 "$OUT/folding-evidence.log" | while read -r line; do say "  | $line"; done
  say "GATE40_FAIL folding_evidence"
  exit 1
}
say "PASS folding_evidence"

say "RUN real_effect_mixed"
PYTHONDONTWRITEBYTECODE=1 python3 "$ROOT/benchmarks/trajectory-gen/collaboration_mixed.py" \
  --instance django__django-14404 --out-dir "$OUT/mixed" \
  --fixture "$P0" --nydusd "$NYDUSD" --firecracker "$FC" \
  >"$OUT/mixed.log" 2>&1 || {
  tail -60 "$OUT/mixed.log" | while read -r line; do say "  | $line"; done
  say "GATE40_FAIL real_effect_mixed"
  exit 1
}
say "PASS real_effect_mixed"
say "SCOPE: four real-LLM host episodes and one three-guest mixed cell;"
say "SCOPE: derived topology only; no live model, natural multi-agent trace, TLS, or ACL."
say "GATE40_PASS (5 checks)"
