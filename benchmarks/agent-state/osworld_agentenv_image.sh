#!/usr/bin/env bash
# osworld_agentenv_image — build the OSWorld desktop image for the
# osworld-agentenv-fc arm and push it to a local registry.
#
# AgentENV ingests images via regctl from a registry (AGENTS.md: "all
# registry access goes through regctl"), so the desktop rootfs goes:
#   tar -> docker import -> localhost:5000/osworld-desktop:latest
# The server's first sandboxes-cold converts OCI -> overlaybd (slow, once).
#
# HEAVY IO (~31 GB through docker twice) — never run while a benchmark
# cell is live. Docker data-root is /mnt/disk/docker (251G free at
# authoring); the registry volume lives there too.
#
# Usage: osworld_agentenv_image.sh
set -euo pipefail

# the FC-fixture INJECTED tree (carries /opt/agentstate/{setup,tasks,...}) —
# per-task setup tarballs ride the image because envd wedges on large
# POST /files uploads (097 repro: debug_aenv_upload.py)
SRC=/mnt/disk/agentstate/fc-fixture/osworld-desktop/rootfs
# 5000 is the OSWorld docker VM's own server port — registry rides 5050
REG=localhost:5050
IMAGE=$REG/osworld-desktop:latest

[ -d "$SRC" ] || { echo "desktop rootfs missing: $SRC" >&2; exit 1; }

# local registry (docker treats localhost:* as insecure by default)
if ! docker ps --format '{{.Names}}' | grep -qx agentenv-registry; then
  docker rm -f agentenv-registry >/dev/null 2>&1 || true
  docker run -d --restart=unless-stopped -p 5050:5000 \
    --name agentenv-registry registry:2
fi

echo "[osworld-agentenv-image] importing $SRC (31G — takes a while)"
tar -C "$SRC" -cf - . | docker import - "$IMAGE"
echo "[osworld-agentenv-image] pushing $IMAGE"
docker push "$IMAGE"
echo "[osworld-agentenv-image] done: $IMAGE"
