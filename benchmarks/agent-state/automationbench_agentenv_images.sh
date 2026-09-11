#!/usr/bin/env bash
# automationbench_agentenv_images.sh — stage the shared AutomationBench
# fixture image for the ab-agentenv-fc arm in the local registry.
#
# AgentENV ingests images via regctl from a registry (it cannot reach the
# local docker store). Unlike toolathlon_agentenv_images.sh there are NO
# per-task images to build: the heap-state workload's per-task content is
# the task-def JSON (a few KB), which the adapter uploads per cell via
# envd — so this script only tags + pushes the ONE shared fixture image
# (localhost:5050/automationbench-ab:<tag>, tag reused from the registry's
# image field). The ~1GB push happens once; every task then cold-creates
# from the same registry ref.
#
# Usage: automationbench_agentenv_images.sh   (no args)
#   FORCE=1  repush even if already present in the registry
set -euo pipefail

REPO=/home/zzh/agentvfs-public
REG=$REPO/benchmarks/automationbench-gen/automationbench-tasks.json
# 5000 is the OSWorld docker VM's own server port — registry rides 5050
PORT=5050

BASE=$(python3 -c "import json; print(json.load(open('$REG'))['image'])")
TAG=${BASE##*:}   # the registry image reuses the base image's tag
IMAGE=localhost:$PORT/automationbench-ab:$TAG

# the shared image must exist locally (docker tag resolves here; it would
# otherwise try docker.io and fail)
docker image inspect "$BASE" >/dev/null 2>&1 || {
  echo "FATAL: local fixture image $BASE missing — build it: docker build -f benchmarks/automationbench-gen/Dockerfile.agentstate -t $BASE benchmarks/AutomationBench/" >&2
  exit 1
}

# local registry (docker treats localhost:* as insecure by default)
registry_new=0
if ! docker ps --format '{{.Names}}' | grep -qx agentenv-registry; then
  docker rm -f agentenv-registry >/dev/null 2>&1 || true
  docker run -d --restart=unless-stopped -p $PORT:5000 \
    --name agentenv-registry registry:2
  registry_new=1
fi
if [ "$registry_new" = 1 ]; then
  # fresh container needs a beat before it answers; otherwise the
  # skip-check below would spuriously repush
  for _ in $(seq 1 30); do
    curl -sf "http://localhost:$PORT/v2/" >/dev/null && break
    sleep 1
  done
fi

if [ "${FORCE:-0}" != 1 ] \
   && curl -sf "http://localhost:$PORT/v2/automationbench-ab/tags/list" | grep -q "\"$TAG\""; then
  echo "[ab-agentenv] already in registry: $IMAGE (FORCE=1 to repush)"
  exit 0
fi

echo "[ab-agentenv] pushing $BASE -> $IMAGE"
docker tag "$BASE" "$IMAGE"
docker push "$IMAGE"
echo "[ab-agentenv] pushed $IMAGE"
