#!/usr/bin/env bash
# Stage-0 physical RAM-COW feasibility: real KVM + host-backend UFFD-WP,
# same-VA copy-up, sibling/template isolation and granule/VMA metrics.
# All build products, temporary files and evidence live under /mnt/disk.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
FC_REPO="$ROOT/thirdparty/firecracker"
BASE=${COW_STAGE0_BASE:-/mnt/disk/pando-ram-cow-stage0}
RUN_ID=$(date -u +%Y%m%dT%H%M%SZ)
RUN_DIR=${COW_STAGE0_OUT:-$BASE/$RUN_ID}
TARGET_DIR=${CARGO_TARGET_DIR:-$BASE/target}
mkdir -p "$RUN_DIR/out" "$RUN_DIR/tmp" "$TARGET_DIR"

{
  echo "run_id=$RUN_ID"
  echo "root_commit=$(git -C "$ROOT" rev-parse HEAD)"
  echo "firecracker_commit=$(git -C "$FC_REPO" rev-parse HEAD)"
  echo "cow_spike_sha256=$(sha256sum "$FC_REPO/src/vmm/tests/cow_spike.rs" | awk '{print $1}')"
  echo "uname=$(uname -a)"
  echo "max_map_count=$(< /proc/sys/vm/max_map_count)"
  echo "rustc=$(rustc --version)"
  echo "cargo=$(cargo --version)"
} > "$RUN_DIR/environment.txt"

export TMPDIR="$RUN_DIR/tmp"
export CARGO_TARGET_DIR="$TARGET_DIR"
export AGENTVFS_COW_STAGE0_OUT="$RUN_DIR/out"
set +e
(
  cd "$FC_REPO"
  timeout 60s cargo test -p vmm --test cow_spike -- \
    --ignored --nocapture --test-threads=1
) 2>&1 | tee "$RUN_DIR/build-run.log"
rc=${PIPESTATUS[0]}
set -e
if [[ $rc -ne 0 ]]; then
  echo "COW stage-0 test failed rc=$rc; evidence=$RUN_DIR" >&2
  exit "$rc"
fi

python3 - "$RUN_DIR" <<'PY'
import hashlib
import json
import pathlib
import sys

run = pathlib.Path(sys.argv[1])
real_path = run / "out" / "real-kvm-result.json"
granule_path = run / "out" / "granule-results.json"
cross_path = run / "out" / "cross-process-result.json"
real = json.loads(real_path.read_text())
granules = json.loads(granule_path.read_text())
cross = json.loads(cross_path.read_text())
assert real["result"] == "pass", real
assert real["copy_ups"] == 1, real
assert real["sibling_copy_ups"] == 2, real
assert real["kvm_fault_flags"] & 3 == 3, real
assert real["backend_fault_flags"] & 3 == 3, real
assert all(real["checks"].values()), real["checks"]
assert granules["result"] == "pass", granules
assert [g["granule_bytes"] for g in granules["granules"]] == [4096, 65536, 2097152]
assert all(g["copy_ups"] == 4 and len(g["copy_up_us"]) == 4 for g in granules["granules"])
assert cross["result"] == "pass", cross
assert cross["copy_ups"] == 65 and len(cross["copy_up_us"]) == 64, cross
assert cross["kvm_fault_flags"] & 3 == 3 and cross["backend_fault_flags"] & 3 == 3, cross
assert all(cross["checks"].values()), cross["checks"]
assert cross["clean"]["shared_pss_kib"] > 0
assert cross["dirty"]["shared_pss_kib"] * 100 <= cross["independent_control"]["total_control_pss_kib"] * 60

def sha256(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()

summary = {
    "schema": 1,
    "result": "pass",
    "real_kvm": real,
    "granules": granules["granules"],
    "cross_process": cross,
    "artifacts": {
        "environment": "environment.txt",
        "build_run_log": "build-run.log",
        "real_kvm_json": "out/real-kvm-result.json",
        "granule_json": "out/granule-results.json",
        "cross_process_json": "out/cross-process-result.json",
    },
    "evidence_sha256": {
        "real-kvm-result.json": sha256(real_path),
        "granule-results.json": sha256(granule_path),
        "cross-process-result.json": sha256(cross_path),
        "build-run.log": sha256(run / "build-run.log"),
    },
}
(run / "validation.json").write_text(json.dumps(summary, indent=2) + "\n")
print(f"COW_STAGE0_PASS evidence={run}")
PY
