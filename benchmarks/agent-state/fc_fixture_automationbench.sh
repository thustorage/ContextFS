#!/usr/bin/env bash
# fc_fixture_automationbench.sh — AutomationBench variant of
# fc_fixture_toolathlon.sh: per frozen task, the injected rootfs -> RAFS pack.
#
# Usage: fc_fixture_automationbench.sh <task_id> [--dax]
#
# Inputs:
#   /mnt/disk/agentstate/rootfs/automationbench/   the ONE shared rootfs
#                                             (docker export of the shared
#                                             local image; built by
#                                             automationbench_rootfs_export.sh
#                                             — its .exported marker is
#                                             required)
#   benchmarks/automationbench-gen/frozen/<task>.steps.jsonl
#   benchmarks/automationbench-gen/tasks/<task>.json (the task def)
#   benchmarks/automationbench-gen/ab_playback.py (the in-guest helper)
# Outputs (under /mnt/disk/agentstate/fc-fixture/ab-<task>/):
#   boot.rafs + blobs/     RAFS pack of the injected rootfs
# The shared vmlinuz/irfs.cpio.gz are REQUIRED to already exist (built by
# fc_fixture.sh); this script never rebuilds them.
set -euo pipefail

if [ $# -lt 1 ] || [ $# -gt 2 ]; then
  echo "usage: fc_fixture_automationbench.sh <task_id> [--dax]" >&2
  exit 2
fi
IID="$1"
REPO=/home/zzh/agentvfs-public
FIX=${AGENTVFS_FC_FIXTURE:-/mnt/disk/agentstate/fc-fixture}
SRC=/mnt/disk/agentstate/rootfs/automationbench
SCRATCH=${AGENTVFS_FC_TMP:-/mnt/disk/tmp}
OUT=$FIX/ab-$IID
BUILD=${AGENTVFS_FC_BUILD_ROOT:-$FIX}
ROOTFS=$BUILD/ab-$IID/rootfs
NYDUS_IMAGE=$REPO/thirdparty/nydus/target/debug/nydus-image
ABGEN=$REPO/benchmarks/automationbench-gen
# the image's ENV PATH (lives only in the image config; the FC guest has
# none — the uv venv with automationbench must come first so `python3` in
# guest-init resolves into it when needed)
ENVPATH=/opt/automationbench/.venv/bin:/usr/local/bin:/usr/bin:/sbin:/bin
VENV_PY=/opt/automationbench/.venv/bin/python
# --dax (or AGENTVFS_FC_DAX=1) additionally builds the DAX variant (the
# adapter's default-ON posture): uncompressed pack (DAX maps raw bytes);
# the shared irfs-dax.cpio.gz is REQUIRED, never rebuilt here.
DAX=0
[ "${2:-}" = "--dax" ] && DAX=1
[ "${AGENTVFS_FC_DAX:-}" = "1" ] && DAX=1

[ -f "$SRC/.exported" ] || { echo "shared rootfs missing or unmarked: $SRC — run automationbench_rootfs_export.sh first" >&2; exit 1; }
[ -f "$FIX/vmlinuz" ] && [ -f "$FIX/irfs.cpio.gz" ] || { echo "shared vmlinuz/irfs missing — run fc_fixture.sh once for any SWE instance" >&2; exit 1; }
if [ "$DAX" = "1" ]; then
  [ -f "$FIX/irfs-dax.cpio.gz" ] || { echo "shared irfs-dax.cpio.gz missing — build via fc_fixture.sh --dax" >&2; exit 1; }
fi
command -v python3 >/dev/null || exit 1
python3 -c "import json, sys; sys.exit(0 if '$IID' in json.load(open('$ABGEN/automationbench-tasks.json'))['tasks'] else 1)" \
  || { echo "task $IID not in $ABGEN/automationbench-tasks.json" >&2; exit 1; }
[ -f "$ABGEN/tasks/$IID.json" ] || { echo "task def missing: $ABGEN/tasks/$IID.json — run build_registry.py" >&2; exit 1; }

WORKSPACE=$(python3 -c "import json; print(json.load(open('$ABGEN/automationbench-tasks.json'))['workspace'])")
mkdir -p "$SCRATCH" "$OUT" "$BUILD/ab-$IID"
[ "$(stat -c %d "$SRC")" = "$(stat -c %d "$BUILD")" ] || {
  echo "build root must share a filesystem with $SRC for hardlinked injection" >&2
  exit 1
}

# --- 1. injected rootfs (additions only — never mutate hardlinked files) -----
if [ ! -f "$ROOTFS/opt/agentstate/.injected-ab" ]; then
  echo "[fc-fixture-ab] injecting $IID (heap-state: task def + helper; no workspace to seed)"
  rm -rf "$ROOTFS"
  mkdir -p "$OUT"
  # cp -al = HARDLINKS: the shared rootfs serves all 30 tasks, so each
  # injected tree is a link farm, not a copy. Additions (/opt/agentstate)
  # create new inodes and are safe, but NEVER modify/truncate/redirect a
  # file reached via hardlink — write new files instead.
  cp -al "$SRC" "$ROOTFS"
  mkdir -p "$ROOTFS/opt/agentstate/ab-tasks" "$ROOTFS/mirror" "$ROOTFS/testbed" "$ROOTFS/workspace"
  # ^ /mirror stays empty (everything preinstalled — PIP_FIND_LINKS points
  #   at an empty dir and fast-fails, the intended offline behavior);
  #   /testbed is annotate.py's probe dir; /workspace is the registry
  #   workspace (writable, holds nothing — the workload state is the
  #   helper's heap).
  echo "$WORKSPACE" > "$ROOTFS/opt/agentstate/workspace"
  echo "$IID" > "$ROOTFS/opt/agentstate/ab-task"
  echo "$ENVPATH" > "$ROOTFS/opt/agentstate/env-path"
  echo "$VENV_PY" > "$ROOTFS/opt/agentstate/ab-python"
  for shape in linear fanout reset; do
    ann=$(mktemp -d -p "$SCRATCH")
    python3 "$REPO/benchmarks/agent-state/annotate.py" \
      "$ABGEN/frozen/$IID.steps.jsonl" --shape "$shape" --out-dir "$ann" >/dev/null
    cp "$ann/annotated.jsonl" "$ROOTFS/opt/agentstate/steps-$shape.jsonl"
    rm -rf "$ann"
  done
  cp "$ABGEN/tasks/$IID.json" "$ROOTFS/opt/agentstate/ab-tasks/$IID.json"
  cp "$ABGEN/ab_playback.py" "$ROOTFS/opt/agentstate/ab_playback.py"
  touch "$ROOTFS/opt/agentstate/.injected-ab"
fi
# driver/init/helper/task-def freshness (fc_fixture.sh's re-pack lesson)
cp "$REPO/benchmarks/agent-state/replay_driver.py" "$ROOTFS/opt/agentstate/"
cp "$REPO/benchmarks/agent-state/guest-init-automationbench.sh" "$ROOTFS/opt/agentstate/guest-init.sh"
chmod +x "$ROOTFS/opt/agentstate/guest-init.sh"
cp "$ABGEN/ab_playback.py" "$ROOTFS/opt/agentstate/ab_playback.py"
cp "$ABGEN/tasks/$IID.json" "$ROOTFS/opt/agentstate/ab-tasks/$IID.json"
echo "$ENVPATH" > "$ROOTFS/opt/agentstate/env-path"
for shape in linear fanout reset; do
  src="$ABGEN/frozen/$IID.steps.jsonl"
  dst="$ROOTFS/opt/agentstate/steps-$shape.jsonl"
  if [ "$REPO/benchmarks/agent-state/annotate.py" -nt "$dst" ] \
     || [ "$src" -nt "$dst" ]; then
    echo "[fc-fixture-ab] re-annotating $shape steps for $IID"
    ann=$(mktemp -d -p "$SCRATCH")
    python3 "$REPO/benchmarks/agent-state/annotate.py" \
      "$src" --shape "$shape" --out-dir "$ann" >/dev/null
    cp "$ann/annotated.jsonl" "$dst"
    rm -rf "$ann"
  fi
done
gcc -static -O2 -Wall -Wextra -o "$ROOTFS/opt/agentstate/rbapply" \
  "$REPO/benchmarks/agent-state/rbapply.c"

# --- 2. RAFS pack -------------------------------------------------------------
BOOT_TMP="$OUT/.boot.rafs.tmp.$$"
BOOT_DAX_TMP="$OUT/.boot-dax.rafs.tmp.$$"
STAMP_TMP="$OUT/.input-sha256.tmp.$$"
trap 'rm -f "$BOOT_TMP" "$BOOT_DAX_TMP" "$STAMP_TMP"' EXIT
if [ ! -s "$OUT/boot.rafs" ] || [ "$ROOTFS/opt/agentstate/replay_driver.py" -nt "$OUT/boot.rafs" ] \
   || [ "$ROOTFS/opt/agentstate/guest-init.sh" -nt "$OUT/boot.rafs" ] \
   || [ "$ROOTFS/opt/agentstate/ab_playback.py" -nt "$OUT/boot.rafs" ] \
   || [ "$ROOTFS/opt/agentstate/ab-tasks/$IID.json" -nt "$OUT/boot.rafs" ] \
   || [ "$ROOTFS/opt/agentstate/rbapply" -nt "$OUT/boot.rafs" ]; then
  echo "[fc-fixture-ab] packing RAFS for $IID"
  mkdir -p "$OUT/blobs"
  rm -f "$BOOT_TMP"
  "$NYDUS_IMAGE" create -t dir-rafs -B "$BOOT_TMP" -D "$OUT/blobs" "$ROOTFS"
  mv -f "$BOOT_TMP" "$OUT/boot.rafs"
fi

# --- 2b. DAX pack variant (uncompressed; see fc_fixture.sh §2b) --------------
if [ "$DAX" = "1" ]; then
  if [ ! -s "$OUT/boot-dax.rafs" ] || [ "$ROOTFS/opt/agentstate/replay_driver.py" -nt "$OUT/boot-dax.rafs" ] \
     || [ "$ROOTFS/opt/agentstate/guest-init.sh" -nt "$OUT/boot-dax.rafs" ] \
     || [ "$ROOTFS/opt/agentstate/ab_playback.py" -nt "$OUT/boot-dax.rafs" ] \
     || [ "$ROOTFS/opt/agentstate/ab-tasks/$IID.json" -nt "$OUT/boot-dax.rafs" ] \
     || [ "$ROOTFS/opt/agentstate/rbapply" -nt "$OUT/boot-dax.rafs" ]; then
    echo "[fc-fixture-ab] packing DAX RAFS (uncompressed) for $IID"
    mkdir -p "$OUT/blobs-dax"
    rm -f "$BOOT_DAX_TMP"
    "$NYDUS_IMAGE" create -t dir-rafs -B "$BOOT_DAX_TMP" -D "$OUT/blobs-dax" \
      --compressor none "$ROOTFS"
    mv -f "$BOOT_DAX_TMP" "$OUT/boot-dax.rafs"
  fi
fi

sha256sum \
  "$REPO/benchmarks/agent-state/replay_driver.py" \
  "$REPO/benchmarks/agent-state/guest-init-automationbench.sh" \
  "$REPO/benchmarks/agent-state/annotate.py" \
  "$REPO/benchmarks/agent-state/rbapply.c" \
  "$ABGEN/ab_playback.py" \
  "$ABGEN/tasks/$IID.json" \
  "$ABGEN/frozen/$IID.steps.jsonl" > "$STAMP_TMP"
mv -f "$STAMP_TMP" "$OUT/.input-sha256"

echo "[fc-fixture-ab] ready: $OUT"
