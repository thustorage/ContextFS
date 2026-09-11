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
FIX=/mnt/disk/agentstate/fc-fixture
SRC=/mnt/disk/agentstate/rootfs/automationbench
OUT=$FIX/ab-$IID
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
mkdir -p /mnt/disk/tmp   # host tmp policy: scratch lives here, never /tmp

# --- 1. injected rootfs (additions only — never mutate hardlinked files) -----
if [ ! -f "$OUT/rootfs/opt/agentstate/.injected-ab" ]; then
  echo "[fc-fixture-ab] injecting $IID (heap-state: task def + helper; no workspace to seed)"
  rm -rf "$OUT/rootfs"
  mkdir -p "$OUT"
  # cp -al = HARDLINKS: the shared rootfs serves all 30 tasks, so each
  # injected tree is a link farm, not a copy. Additions (/opt/agentstate)
  # create new inodes and are safe, but NEVER modify/truncate/redirect a
  # file reached via hardlink — write new files instead.
  cp -al "$SRC" "$OUT/rootfs"
  mkdir -p "$OUT/rootfs/opt/agentstate/ab-tasks" "$OUT/rootfs/mirror" "$OUT/rootfs/testbed" "$OUT/rootfs/workspace"
  # ^ /mirror stays empty (everything preinstalled — PIP_FIND_LINKS points
  #   at an empty dir and fast-fails, the intended offline behavior);
  #   /testbed is annotate.py's probe dir; /workspace is the registry
  #   workspace (writable, holds nothing — the workload state is the
  #   helper's heap).
  echo "$WORKSPACE" > "$OUT/rootfs/opt/agentstate/workspace"
  echo "$IID" > "$OUT/rootfs/opt/agentstate/ab-task"
  echo "$ENVPATH" > "$OUT/rootfs/opt/agentstate/env-path"
  echo "$VENV_PY" > "$OUT/rootfs/opt/agentstate/ab-python"
  for shape in linear fanout reset; do
    ann=$(mktemp -d -p /mnt/disk/tmp)
    python3 "$REPO/benchmarks/agent-state/annotate.py" \
      "$ABGEN/frozen/$IID.steps.jsonl" --shape "$shape" --out-dir "$ann" >/dev/null
    cp "$ann/annotated.jsonl" "$OUT/rootfs/opt/agentstate/steps-$shape.jsonl"
    rm -rf "$ann"
  done
  cp "$ABGEN/tasks/$IID.json" "$OUT/rootfs/opt/agentstate/ab-tasks/$IID.json"
  cp "$ABGEN/ab_playback.py" "$OUT/rootfs/opt/agentstate/ab_playback.py"
  touch "$OUT/rootfs/opt/agentstate/.injected-ab"
fi
# driver/init/helper/task-def freshness (fc_fixture.sh's re-pack lesson)
cp "$REPO/benchmarks/agent-state/replay_driver.py" "$OUT/rootfs/opt/agentstate/"
cp "$REPO/benchmarks/agent-state/guest-init-automationbench.sh" "$OUT/rootfs/opt/agentstate/guest-init.sh"
chmod +x "$OUT/rootfs/opt/agentstate/guest-init.sh"
cp "$ABGEN/ab_playback.py" "$OUT/rootfs/opt/agentstate/ab_playback.py"
cp "$ABGEN/tasks/$IID.json" "$OUT/rootfs/opt/agentstate/ab-tasks/$IID.json"
echo "$ENVPATH" > "$OUT/rootfs/opt/agentstate/env-path"
for shape in linear fanout reset; do
  src="$ABGEN/frozen/$IID.steps.jsonl"
  dst="$OUT/rootfs/opt/agentstate/steps-$shape.jsonl"
  if [ "$REPO/benchmarks/agent-state/annotate.py" -nt "$dst" ] \
     || [ "$src" -nt "$dst" ]; then
    echo "[fc-fixture-ab] re-annotating $shape steps for $IID"
    ann=$(mktemp -d -p /mnt/disk/tmp)
    python3 "$REPO/benchmarks/agent-state/annotate.py" \
      "$src" --shape "$shape" --out-dir "$ann" >/dev/null
    cp "$ann/annotated.jsonl" "$dst"
    rm -rf "$ann"
  fi
done
gcc -static -O2 -Wall -Wextra -o "$OUT/rootfs/opt/agentstate/rbapply" \
  "$REPO/benchmarks/agent-state/rbapply.c"

# --- 2. RAFS pack -------------------------------------------------------------
if [ ! -f "$OUT/boot.rafs" ] || [ "$OUT/rootfs/opt/agentstate/replay_driver.py" -nt "$OUT/boot.rafs" ] \
   || [ "$OUT/rootfs/opt/agentstate/guest-init.sh" -nt "$OUT/boot.rafs" ] \
   || [ "$OUT/rootfs/opt/agentstate/ab_playback.py" -nt "$OUT/boot.rafs" ] \
   || [ "$OUT/rootfs/opt/agentstate/ab-tasks/$IID.json" -nt "$OUT/boot.rafs" ] \
   || [ "$OUT/rootfs/opt/agentstate/rbapply" -nt "$OUT/boot.rafs" ]; then
  echo "[fc-fixture-ab] packing RAFS for $IID"
  mkdir -p "$OUT/blobs"
  "$NYDUS_IMAGE" create -t dir-rafs -B "$OUT/boot.rafs" -D "$OUT/blobs" "$OUT/rootfs"
fi

# --- 2b. DAX pack variant (uncompressed; see fc_fixture.sh §2b) --------------
if [ "$DAX" = "1" ]; then
  if [ ! -f "$OUT/boot-dax.rafs" ] || [ "$OUT/rootfs/opt/agentstate/replay_driver.py" -nt "$OUT/boot-dax.rafs" ] \
     || [ "$OUT/rootfs/opt/agentstate/guest-init.sh" -nt "$OUT/boot-dax.rafs" ] \
     || [ "$OUT/rootfs/opt/agentstate/ab_playback.py" -nt "$OUT/boot-dax.rafs" ] \
     || [ "$OUT/rootfs/opt/agentstate/ab-tasks/$IID.json" -nt "$OUT/boot-dax.rafs" ] \
     || [ "$OUT/rootfs/opt/agentstate/rbapply" -nt "$OUT/boot-dax.rafs" ]; then
    echo "[fc-fixture-ab] packing DAX RAFS (uncompressed) for $IID"
    mkdir -p "$OUT/blobs-dax"
    "$NYDUS_IMAGE" create -t dir-rafs -B "$OUT/boot-dax.rafs" -D "$OUT/blobs-dax" \
      --compressor none "$OUT/rootfs"
  fi
fi

echo "[fc-fixture-ab] ready: $OUT"
