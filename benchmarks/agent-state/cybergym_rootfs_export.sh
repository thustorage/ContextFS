#!/usr/bin/env bash
# cybergym_rootfs_export.sh — export the canonical rootfs for CyberGym
# tasks (fc_fixture_cybergym.sh's SRC): docker export of each task's
# digest-pinned local agentstate image, extracted to
# /mnt/disk/agentstate/rootfs/cg-<task>/.
#
# Per-task loop (the tb_rootfs_export.sh pattern — each task has its OWN
# image, unlike Toolathlon's single shared rootfs).
#
# Disk warning: the images are 0.6–15GB each (~25GB total for the 10-task
# subset) — the exports need roughly that much free space again under
# /mnt/disk/agentstate/rootfs/. fc_fixture_cybergym.sh's injected trees are
# full copies (cp -a) of these exports.
#
# Usage: cybergym_rootfs_export.sh [task ...]   (default: all registry tasks)
set -euo pipefail

REPO=/home/zzh/agentvfs-public
REG=$REPO/benchmarks/cybergym-gen/cybergym-tasks.json
ROOT=/mnt/disk/agentstate/rootfs

if [ "$#" -gt 0 ]; then
  TASKS=("$@")
else
  mapfile -t TASKS < <(python3 -c "
import json
for t in sorted(json.load(open('$REG'))['tasks']):
    print(t)")
fi

for t in "${TASKS[@]}"; do
  dst="$ROOT/cg-$t"
  if [ -f "$dst/.exported" ]; then
    echo "[cg-rootfs] $t already exported"
    continue
  fi
  img=$(python3 -c "import json; print(json.load(open('$REG'))['tasks']['$t']['image'])")
  digest=$(python3 -c "import json; print(json.load(open('$REG'))['tasks']['$t']['image_digest'])")
  # digest pin (the registry stores the local image ID, no hub digest)
  img_id=$(docker image inspect -f '{{.Id}}' "$img" 2>/dev/null) || {
    echo "FATAL: local image $img missing — build it: benchmarks/cybergym-gen/build_task_images.sh $t" >&2
    exit 1
  }
  if [ -n "$digest" ] && [ "$img_id" != "$digest" ]; then
    echo "FATAL: $img has ID $img_id but the registry pins $digest (image rebuilt?) — realign cybergym-tasks.json" >&2
    exit 1
  fi
  echo "[cg-rootfs] exporting $t <- $img"
  rm -rf "$dst.tmp"
  mkdir -p "$dst.tmp"
  c=$(docker create "$img" true)
  # --exclude='dev/*': the 16.04-era images ship static /dev device nodes
  # that non-root tar cannot mknod; the FC guest gets a real devtmpfs from
  # the initrd anyway (guest-init's v5-cause-C note), so nothing needs them
  docker export "$c" | tar -x --exclude='dev/*' -C "$dst.tmp"
  # non-root tar drops /tmp's 1777 mode (sticky bits need --same-permissions
  # = root) — restore it: bash 5.0 packs use /tmp for heredoc temp files
  # (the TMPDIR=/dev/shm guest-init workaround covers the FC side)
  chmod 1777 "$dst.tmp/tmp" 2>/dev/null || true
  docker rm "$c" >/dev/null
  touch "$dst.tmp/.exported"
  rm -rf "$dst"
  mv "$dst.tmp" "$dst"
  echo "[cg-rootfs] $t done ($(du -sh "$dst" | cut -f1))"
done
echo "[cg-rootfs] all done"
