#!/usr/bin/env bash
# tb_rootfs_export.sh — export the canonical rootfs for terminal-bench tasks
# (fc_fixture_tb.sh's SRC): docker export of each task's digest-pinned
# prebuilt env image, extracted to /mnt/disk/agentstate/rootfs/tb-<task>/.
#
# Usage: tb_rootfs_export.sh [task ...]     (default: all replay_class=clean)
set -euo pipefail

REPO=/home/zzh/agentvfs-public
REG=$REPO/benchmarks/terminal-bench-gen/tb-tasks.json
ROOT=/mnt/disk/agentstate/rootfs

if [ "$#" -gt 0 ]; then
  TASKS=("$@")
else
  mapfile -t TASKS < <(python3 -c "
import json
for t, v in json.load(open('$REG')).items():
    if v['replay_class'] == 'clean':
        print(t)")
fi

for t in "${TASKS[@]}"; do
  dst="$ROOT/tb-$t"
  if [ -f "$dst/.exported" ]; then
    echo "[tb-rootfs] $t already exported"
    continue
  fi
  img=$(python3 -c "import json; print(json.load(open('$REG'))['$t']['image'])")
  echo "[tb-rootfs] exporting $t <- ${img%%@*}"
  rm -rf "$dst.tmp"
  mkdir -p "$dst.tmp"
  c=$(docker create "$img" true)
  docker export "$c" | tar -x -C "$dst.tmp"
  docker rm "$c" >/dev/null
  touch "$dst.tmp/.exported"
  rm -rf "$dst"
  mv "$dst.tmp" "$dst"
  echo "[tb-rootfs] $t done ($(du -sh "$dst" | cut -f1))"
done
echo "[tb-rootfs] all done"
