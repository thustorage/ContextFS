#!/usr/bin/env bash
# fc_fixture_toolathlon.sh — Toolathlon variant of fc_fixture_tb.sh: per
# frozen Toolathlon task, the injected rootfs -> RAFS pack.
#
# Usage: fc_fixture_toolathlon.sh <task_name> [--dax]
#
# Inputs:
#   /mnt/disk/agentstate/rootfs/toolathlon/   the ONE shared rootfs
#                                             (docker export of the shared
#                                             local image; built by
#                                             toolathlon_rootfs_export.sh —
#                                             its .exported marker is
#                                             required)
#   benchmarks/toolathlon-gen/frozen/<task>.steps.jsonl
#   benchmarks/toolathlon-gen/toolathlon-tasks.json (shared workspace)
# Outputs (under /mnt/disk/agentstate/fc-fixture/ta-<task>/):
#   boot.rafs + blobs/     RAFS pack of the injected rootfs
# The shared vmlinuz/irfs.cpio.gz are REQUIRED to already exist (built by
# fc_fixture.sh); this script never rebuilds them.
set -euo pipefail

if [ $# -lt 1 ] || [ $# -gt 2 ]; then
  echo "usage: fc_fixture_toolathlon.sh <task_name> [--dax]" >&2
  exit 2
fi
IID="$1"
REPO=/home/zzh/agentvfs-public
FIX=/mnt/disk/agentstate/fc-fixture
SRC=/mnt/disk/agentstate/rootfs/toolathlon
OUT=$FIX/ta-$IID
NYDUS_IMAGE=$REPO/thirdparty/nydus/target/debug/nydus-image
TAGEN=$REPO/benchmarks/toolathlon-gen
# the shared image's ENV PATH (lives only in the image config; the FC guest
# has none — pip3's console scripts install to /root/.local/bin)
ENVPATH=/root/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
# --dax (or AGENTVFS_FC_DAX=1) additionally builds the DAX variant (the
# adapter's default-ON posture since 2026-09-01): uncompressed pack (DAX
# maps raw bytes); the shared irfs-dax.cpio.gz is REQUIRED, never rebuilt
# here (fc_fixture.sh owns it).
DAX=0
[ "${2:-}" = "--dax" ] && DAX=1
[ "${AGENTVFS_FC_DAX:-}" = "1" ] && DAX=1

[ -f "$SRC/.exported" ] || { echo "shared rootfs missing or unmarked: $SRC — run toolathlon_rootfs_export.sh first" >&2; exit 1; }
[ -f "$FIX/vmlinuz" ] && [ -f "$FIX/irfs.cpio.gz" ] || { echo "shared vmlinuz/irfs missing — run fc_fixture.sh once for any SWE instance" >&2; exit 1; }
if [ "$DAX" = "1" ]; then
  [ -f "$FIX/irfs-dax.cpio.gz" ] || { echo "shared irfs-dax.cpio.gz missing — build via fc_fixture.sh --dax" >&2; exit 1; }
fi
command -v python3 >/dev/null || exit 1
python3 -c "import json, sys; sys.exit(0 if '$IID' in json.load(open('$TAGEN/toolathlon-tasks.json'))['tasks'] else 1)" \
  || { echo "task $IID not in $TAGEN/toolathlon-tasks.json" >&2; exit 1; }

WORKSPACE=$(python3 -c "import json; print(json.load(open('$TAGEN/toolathlon-tasks.json'))['workspace'])")
mkdir -p /mnt/disk/tmp   # host tmp policy: scratch lives here, never /tmp

# --- 1. injected rootfs (additions only — never mutate hardlinked files) -----
if [ ! -f "$OUT/rootfs/opt/agentstate/.injected-ta" ]; then
  echo "[fc-fixture-ta] injecting $IID (workspace $WORKSPACE)"
  rm -rf "$OUT/rootfs"
  mkdir -p "$OUT"
  # cp -al = HARDLINKS: the ~11GB shared rootfs serves all 15 tasks, so each
  # injected tree is a link farm, not a copy. Additions (/opt/agentstate,
  # /mirror, /testbed, workspace seeding) create new inodes and are safe,
  # but NEVER modify/truncate/redirect a file reached via hardlink — write
  # new files instead (rm on an injected link only drops this tree's
  # reference; the shared rootfs keeps its own, so inodes there survive).
  cp -al "$SRC" "$OUT/rootfs"
  mkdir -p "$OUT/rootfs/opt/agentstate" "$OUT/rootfs/mirror" "$OUT/rootfs/testbed"
  # ^ /mirror stays empty (no offline wheel store — everything the tasks
  #   need is preinstalled in the image; PIP_FIND_LINKS pointing at empty
  #   dirs fast-fails, the intended offline behavior);
  #   /testbed is annotate.py's probe dir on every arm.
  echo "$WORKSPACE" > "$OUT/rootfs/opt/agentstate/workspace"
  # the image's ENV PATH: docker exec inherited it at generation; the FC
  # guest has no image config, so guest-init-toolathlon.sh prepends it
  # explicitly
  echo "$ENVPATH" > "$OUT/rootfs/opt/agentstate/env-path"
  # no env.sh: unlike tb-tasks.json, the registry carries no per-task ENV
  for shape in linear fanout reset; do
    ann=$(mktemp -d -p /mnt/disk/tmp)
    python3 "$REPO/benchmarks/agent-state/annotate.py" \
      "$TAGEN/frozen/$IID.steps.jsonl" --shape "$shape" --out-dir "$ann" >/dev/null
    cp "$ann/annotated.jsonl" "$OUT/rootfs/opt/agentstate/steps-$shape.jsonl"
    rm -rf "$ann"
  done
  # per-task workspace, seeded host-side; --out must be empty or not exist
  # (seeder contract), and the shared image may carry its own /workspace —
  # dropping the injected (hardlinked) copy removes only this tree's links,
  # never the shared rootfs's files. Reseeding after seeder/task-data
  # changes: rm -rf "$OUT/rootfs" and rerun.
  rm -rf "$OUT/rootfs/workspace"
  python3 "$TAGEN/seed_workspace.py" "$IID" --out "$OUT/rootfs/workspace"
  touch "$OUT/rootfs/opt/agentstate/.injected-ta"
fi
# driver/init/steps freshness (fc_fixture.sh's re-pack lesson applies here too)
cp "$REPO/benchmarks/agent-state/replay_driver.py" "$OUT/rootfs/opt/agentstate/"
cp "$REPO/benchmarks/agent-state/guest-init-toolathlon.sh" "$OUT/rootfs/opt/agentstate/guest-init.sh"
chmod +x "$OUT/rootfs/opt/agentstate/guest-init.sh"
# env-path refreshes like the driver/init (it postdates the first injections)
echo "$ENVPATH" > "$OUT/rootfs/opt/agentstate/env-path"
for shape in linear fanout reset; do
  src="$TAGEN/frozen/$IID.steps.jsonl"
  dst="$OUT/rootfs/opt/agentstate/steps-$shape.jsonl"
  if [ "$REPO/benchmarks/agent-state/annotate.py" -nt "$dst" ] \
     || [ "$src" -nt "$dst" ]; then
    echo "[fc-fixture-ta] re-annotating $shape steps for $IID"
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
   || [ "$OUT/rootfs/opt/agentstate/rbapply" -nt "$OUT/boot.rafs" ]; then
  echo "[fc-fixture-ta] packing RAFS for $IID"
  mkdir -p "$OUT/blobs"
  "$NYDUS_IMAGE" create -t dir-rafs -B "$OUT/boot.rafs" -D "$OUT/blobs" "$OUT/rootfs"
fi

# --- 2b. DAX pack variant (uncompressed; see fc_fixture.sh §2b) --------------
if [ "$DAX" = "1" ]; then
  if [ ! -f "$OUT/boot-dax.rafs" ] || [ "$OUT/rootfs/opt/agentstate/replay_driver.py" -nt "$OUT/boot-dax.rafs" ] \
     || [ "$OUT/rootfs/opt/agentstate/guest-init.sh" -nt "$OUT/boot-dax.rafs" ] \
     || [ "$OUT/rootfs/opt/agentstate/rbapply" -nt "$OUT/boot-dax.rafs" ]; then
    echo "[fc-fixture-ta] packing DAX RAFS (uncompressed) for $IID"
    mkdir -p "$OUT/blobs-dax"
    "$NYDUS_IMAGE" create -t dir-rafs -B "$OUT/boot-dax.rafs" -D "$OUT/blobs-dax" \
      --compressor none "$OUT/rootfs"
  fi
fi

echo "[fc-fixture-ta] ready: $OUT"
