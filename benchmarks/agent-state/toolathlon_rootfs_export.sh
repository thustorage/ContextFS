#!/usr/bin/env bash
# toolathlon_rootfs_export.sh — one-time export of the shared Toolathlon
# rootfs (fc_fixture_toolathlon.sh's SRC): docker export of the local
# derivative image toolathlon-task-image-agentstate:20260909, extracted to
# /mnt/disk/agentstate/rootfs/toolathlon/.
#
# All 15 tasks share this ONE image (per-task content is only the seeded
# /workspace, built host-side at fixture time by seed_workspace.py), so
# unlike tb_rootfs_export.sh there is no per-task loop here.
#
# Disk warning: the image is ~11.3 GB — the export needs roughly that much
# free space again under /mnt/disk/agentstate/rootfs/. The per-task
# injected trees are cp -al hardlink copies of this export, so it stays the
# only full physical copy.
#
# Usage: toolathlon_rootfs_export.sh   (no args; idempotent via .exported)
set -euo pipefail

REPO=/home/zzh/agentvfs-public
REG=$REPO/benchmarks/toolathlon-gen/toolathlon-tasks.json
ROOT=/mnt/disk/agentstate/rootfs
DST=$ROOT/toolathlon

if [ -f "$DST/.exported" ]; then
  echo "[ta-rootfs] already exported: $DST"
  exit 0
fi

IMG=$(python3 -c "import json; print(json.load(open('$REG'))['image'])")
DIGEST=$(python3 -c "import json; print(json.load(open('$REG'))['image_digest'])")
# digest pin (the registry stores the local image ID, no hub digest)
img_id=$(docker image inspect -f '{{.Id}}' "$IMG" 2>/dev/null) || {
  echo "FATAL: local image $IMG missing — build it: docker build -f benchmarks/toolathlon-gen/Dockerfile.agentstate -t $IMG benchmarks/toolathlon-gen/" >&2
  exit 1
}
[ "$img_id" = "$DIGEST" ] || {
  echo "FATAL: $IMG has ID $img_id but the registry pins $DIGEST (image rebuilt?) — realign toolathlon-tasks.json" >&2
  exit 1
}

echo "[ta-rootfs] exporting $IMG ($DIGEST) — image is ~11.3GB: needs that much free disk and a few minutes"
rm -rf "$DST.tmp"
mkdir -p "$DST.tmp"
c=$(docker create "$IMG" true)
docker export "$c" | tar -x -C "$DST.tmp"
docker rm "$c" >/dev/null
touch "$DST.tmp/.exported"
rm -rf "$DST"
mv "$DST.tmp" "$DST"
echo "[ta-rootfs] done ($(du -sh "$DST" | cut -f1))"
