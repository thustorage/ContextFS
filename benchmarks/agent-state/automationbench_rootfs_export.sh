#!/usr/bin/env bash
# automationbench_rootfs_export.sh — one-time export of the shared
# AutomationBench rootfs (fc_fixture_automationbench.sh's SRC): docker
# export of the local fixture image automationbench-agentstate:20260910,
# extracted to /mnt/disk/agentstate/rootfs/automationbench/.
#
# All 30 tasks share this ONE image (per-task content is only the task-def
# JSON + steps, injected at fixture time), so like
# toolathlon_rootfs_export.sh there is no per-task loop here.
#
# Disk warning: the image is ~1 GB (python:3.13-slim + the uv venv) — the
# export needs roughly that much free space again under
# /mnt/disk/agentstate/rootfs/. The per-task injected trees are cp -al
# hardlink copies of this export, so it stays the only full physical copy.
#
# Usage: automationbench_rootfs_export.sh   (no args; idempotent via .exported)
set -euo pipefail

REPO=/home/zzh/agentvfs-public
REG=$REPO/benchmarks/automationbench-gen/automationbench-tasks.json
ROOT=/mnt/disk/agentstate/rootfs
DST=$ROOT/automationbench

if [ -f "$DST/.exported" ]; then
  echo "[ab-rootfs] already exported: $DST"
  exit 0
fi

IMG=$(python3 -c "import json; print(json.load(open('$REG'))['image'])")
DIGEST=$(python3 -c "import json; print(json.load(open('$REG'))['image_digest'])")
img_id=$(docker image inspect -f '{{.Id}}' "$IMG" 2>/dev/null) || {
  echo "FATAL: local image $IMG missing — build it: docker build -f benchmarks/automationbench-gen/Dockerfile.agentstate -t $IMG benchmarks/AutomationBench/" >&2
  exit 1
}
# digest pin when the registry carries one (the local image ID — no hub
# digest; same convention as toolathlon-tasks.json)
if [ -n "$DIGEST" ] && [ "$img_id" != "$DIGEST" ]; then
  echo "FATAL: $IMG has ID $img_id but the registry pins $DIGEST (image rebuilt?) — realign automationbench-tasks.json" >&2
  exit 1
fi

echo "[ab-rootfs] exporting $IMG ($img_id)"
rm -rf "$DST.tmp"
mkdir -p "$DST.tmp"
c=$(docker create "$IMG" true)
docker export "$c" | tar -x -C "$DST.tmp"
docker rm "$c" >/dev/null
touch "$DST.tmp/.exported"
rm -rf "$DST"
mv "$DST.tmp" "$DST"
echo "[ab-rootfs] done ($(du -sh "$DST" | cut -f1))"
