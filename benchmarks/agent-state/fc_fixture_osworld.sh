#!/usr/bin/env bash
# fc-fixture-osworld: ONE injected OSWorld desktop rootfs -> ONE RAFS pack
# carrying every frozen OSWorld task's annotated steps (all shapes). The
# guest picks the workload via astask=/asshape= boot args
# (guest-init-desktop.sh, baked as /opt/agentstate/guest-init.sh).
#
# Source tree: /mnt/disk/agentstate/rootfs/osworld-desktop (extracted from
# the OSWorld v2 qcow2 + Xvfb/openbox injection — see osworld-gen README).
#
# Usage: fc_fixture_osworld.sh [--dax]
set -euo pipefail

REPO=/home/zzh/agentvfs-public
FIX=/mnt/disk/agentstate/fc-fixture
SRC=/mnt/disk/agentstate/rootfs/osworld-desktop
OUT=$FIX/osworld-desktop
FROZEN=$REPO/benchmarks/osworld-gen/frozen
NYDUS_IMAGE=$REPO/thirdparty/nydus/target/debug/nydus-image
DAX=0
[ "${1:-}" = "--dax" ] && DAX=1

[ -d "$SRC" ] || { echo "desktop rootfs missing: $SRC" >&2; exit 1; }

# --- 1. injected tree ---------------------------------------------------------
# hardlink copy: instant, no extra disk; injected files are real copies so
# the canonical base stays untouched
if [ ! -f "$OUT/rootfs/opt/agentstate/.injected-desktop" ]; then
  echo "[fc-fixture-osworld] injecting desktop tree"
  rm -rf "$OUT/rootfs"
  mkdir -p "$OUT"
  (cd "$SRC" && cp -al . "$OUT/rootfs")
  mkdir -p "$OUT/rootfs/opt/agentstate/tasks" "$OUT/rootfs/mirror"
  touch "$OUT/rootfs/opt/agentstate/.injected-desktop"
fi
# driver/init/steps evolve between builds — refresh every run (v5 lesson)
cp "$REPO/benchmarks/agent-state/replay_driver.py" "$OUT/rootfs/opt/agentstate/"
cp "$REPO/benchmarks/agent-state/guest-init-desktop.sh" "$OUT/rootfs/opt/agentstate/guest-init.sh"
chmod +x "$OUT/rootfs/opt/agentstate/guest-init.sh"
gcc -static -O2 -Wall -Wextra -o "$OUT/rootfs/opt/agentstate/rbapply" \
  "$REPO/benchmarks/agent-state/rbapply.c"

inject_steps() {  # <task> <shape>
  local t="$1" shape="$2"
  local src="$FROZEN/$t.steps.jsonl"
  local dst="$OUT/rootfs/opt/agentstate/tasks/steps-$t-$shape.jsonl"
  if [ ! -f "$dst" ] || [ "$REPO/benchmarks/agent-state/annotate.py" -nt "$dst" ] \
     || [ "$src" -nt "$dst" ]; then
    ann=$(mktemp -d)
    python3 "$REPO/benchmarks/agent-state/annotate.py" \
      "$src" --shape "$shape" --out-dir "$ann" >/dev/null
    cp "$ann/annotated.jsonl" "$dst"
    cp "$ann"/fork-*-suffix.jsonl "$OUT/rootfs/opt/agentstate/tasks/" 2>/dev/null || true
    rm -rf "$ann"
  fi
}
NTASKS=0
for meta in "$FROZEN"/*.meta.json; do
  t=$(basename "$meta" .meta.json)
  for shape in linear fanout reset; do
    inject_steps "$t" "$shape"
  done
  NTASKS=$((NTASKS + 1))
done
echo "[fc-fixture-osworld] $NTASKS tasks x 3 shapes injected"

# per-task post-setup state (capture_setup_state.py): the FC guest is
# offline, so task setup that downloaded/installed things at generation
# (023: miniconda+ROBOX) rides the pack as tarballs, extracted at boot
mkdir -p "$OUT/rootfs/opt/agentstate/setup"
for tb in /mnt/disk/agentstate/setup-state/*.tar.gz; do
  [ -f "$tb" ] || continue
  dst="$OUT/rootfs/opt/agentstate/setup/$(basename "$tb")"
  [ "$dst" -nt "$tb" ] || cp "$tb" "$dst"
done

# --- 2. RAFS pack -------------------------------------------------------------
# anything under opt/agentstate (driver, init, rbapply, steps, setup
# tarballs) invalidates the pack — steps-only changes must repack too
if [ ! -f "$OUT/boot.rafs" ] || \
   [ -n "$(find "$OUT/rootfs/opt/agentstate" -newer "$OUT/boot.rafs" -print -quit 2>/dev/null)" ]; then
  echo "[fc-fixture-osworld] packing RAFS (31G tree — takes a while)"
  mkdir -p "$OUT/blobs"
  "$NYDUS_IMAGE" create -t dir-rafs -B "$OUT/boot.rafs" -D "$OUT/blobs" "$OUT/rootfs"
fi

if [ "$DAX" = "1" ]; then
  if [ ! -f "$OUT/boot-dax.rafs" ] || \
     [ -n "$(find "$OUT/rootfs/opt/agentstate" -newer "$OUT/boot-dax.rafs" -print -quit 2>/dev/null)" ]; then
    echo "[fc-fixture-osworld] packing DAX RAFS (uncompressed)"
    mkdir -p "$OUT/blobs-dax"
    "$NYDUS_IMAGE" create -t dir-rafs -B "$OUT/boot-dax.rafs" -D "$OUT/blobs-dax" \
      --compressor none "$OUT/rootfs"
  fi
fi
echo "[fc-fixture-osworld] done: $OUT/boot.rafs"
