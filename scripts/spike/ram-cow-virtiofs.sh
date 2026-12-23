#!/usr/bin/env bash
# Real Firecracker + vendored nydusd COW + full virtio-fs acceptance.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
BASE=${COW_REAL_BASE:-/mnt/disk/pando-ram-cow-real}
RUN_DIR=${COW_VIRTIOFS_OUT:-$BASE/run-$(date -u +%Y%m%dT%H%M%SZ)}
FC_TARGET=${COW_FC_TARGET:-$BASE/target-fc}
ROOT_TARGET=${COW_ROOT_TARGET:-$BASE/target-root}
FIXTURE=${COW_FIXTURE:-$BASE/fixture}
KBUILD=${COW_KBUILD:-$BASE/kbuild}
VCPUS=${COW_VCPUS:-2}
GRANULE=${COW_GRANULE:-adaptive}
mkdir -p "$RUN_DIR/tmp" "$RUN_DIR/out" "$BASE/lib"

if [[ ! -e $BASE/lib/libseccomp.so ]]; then
  ln -s /usr/lib/x86_64-linux-gnu/libseccomp.so.2.5.5 "$BASE/lib/libseccomp.so"
fi
export TMPDIR="$RUN_DIR/tmp"
export CARGO_TARGET_DIR="$FC_TARGET"
export RUSTFLAGS="-L $BASE/lib"
(
  cd "$ROOT/thirdparty/firecracker"
  cargo build -p firecracker
) > "$RUN_DIR/build-firecracker.log" 2>&1
(
  cd "$ROOT"
  CARGO_TARGET_DIR="$ROOT_TARGET" cargo build -p nydusd
) > "$RUN_DIR/build-nydusd.log" 2>&1
if [[ ! -f $FIXTURE/vmlinuz-dax ]]; then
  KBUILD="$KBUILD" FIX="$FIXTURE" BASE_CONFIG=/boot/config-7.0.0-44-generic \
    bash "$ROOT/benchmarks/agent-state/kernel-dax/build-guest-kernel.sh" \
    > "$RUN_DIR/build-guest-kernel.log" 2>&1
fi

python3 "$ROOT/scripts/spike/ram-cow-virtiofs.py" \
  --out "$RUN_DIR/out" \
  --firecracker "$FC_TARGET/debug/firecracker" \
  --nydusd "$ROOT_TARGET/debug/nydusd" \
  --kernel "$FIXTURE/vmlinuz-dax" \
  --vcpus "$VCPUS" \
  --granule "$GRANULE" \
  2>&1 | tee "$RUN_DIR/driver.log"

{
  echo "root_commit=$(git -C "$ROOT" rev-parse HEAD)"
  echo "firecracker_commit=$(git -C "$ROOT/thirdparty/firecracker" rev-parse HEAD)"
  echo "cow_spike_sha256=$(sha256sum "$ROOT/scripts/spike/ram-cow-virtiofs.py" | awk '{print $1}')"
  echo "fc_sha256=$(sha256sum "$FC_TARGET/debug/firecracker" | awk '{print $1}')"
  echo "nydusd_sha256=$(sha256sum "$ROOT_TARGET/debug/nydusd" | awk '{print $1}')"
  echo "kernel_sha256=$(sha256sum "$FIXTURE/vmlinuz-dax" | awk '{print $1}')"
  echo "vcpus=$VCPUS"
  echo "granule=$GRANULE"
  echo "uname=$(uname -a)"
} > "$RUN_DIR/environment.txt"

python3 - "$RUN_DIR" <<'PY'
import json
import pathlib
import sys

run = pathlib.Path(sys.argv[1])
result = json.loads((run / "out" / "result.json").read_text())
assert result["result"] == "pass"
assert result["children"]["A"]["copy_up_pages"] >= 128
assert result["children"]["A"]["private_ram_written"]
assert result["children"]["A"]["private_peer_ram_written"]
assert result["children"]["A"]["private_ram_expected"]
assert result["children"]["A"]["private_peer_ram_expected"]
assert result["children"]["A"]["multi_vcpu_writes_completed"]
if result["granule"] == "adaptive":
    for label in ("A", "B"):
        child = result["children"][label]
        assert child["adaptive_4k_copy_ups"] > 0
        assert child["adaptive_64k_copy_ups"] > 0
        assert child["adaptive_promotions"] > 0
        assert child["adaptive_4k_copy_ups"] + child["adaptive_64k_copy_ups"] == child["copy_ups"]
for label in ("A", "B"):
    child = result["children"][label]
    assert child["fence_count"] > 0
    assert sum(child["fence_copy_ups"]) == child["copy_ups"] - child["startup_copy_ups"]
    assert child["fence_vcpu_count"] == result["vcpus"]
    assert child["fence_max_blocked_vcpus"] > 1
    assert child["fc_pause_requests"] == child["fence_count"]
assert all(child["virtiofs_read"] and child["virtiofs_private_write"] for child in result["children"].values())
aggregate = result["aggregate"]
assert aggregate["dirty_shared_pss_kib"] <= aggregate["clean_shared_pss_kib"] + aggregate["independent_control_pss_kib"]
(run / "validation.json").write_text(json.dumps({"schema": 1, "result": "pass", "acceptance": result}, indent=2) + "\n")
print(f"COW_VIRTIOFS_PASS evidence={run}")
PY
