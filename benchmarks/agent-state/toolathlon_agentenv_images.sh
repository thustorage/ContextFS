#!/usr/bin/env bash
# toolathlon_agentenv_images.sh — build the per-task Toolathlon images for
# the ta-agentenv-fc arm and push them to the local registry.
#
# AgentENV ingests images via regctl from a registry, and all 15 tasks
# share one base image, so each task's environment goes: seeded workspace
# (host-side seed_workspace.py) -> docker build FROM the shared local base
# -> localhost:5050/toolathlon-ta-<task>:<tag>. The shared base is NOT
# tagged into the registry — only the per-task images are pushed; the
# first push carries the base's ~11.3GB of layers up once (registry:2
# content-addressed storage dedupes them for every later task, which then
# push only their thin workspace layer).
#
# HEAVY IO (GB-scale docker build + push, seeding IO per task) — never run
# while a benchmark cell is live. Staging dirs live under /mnt/disk/tmp
# (host tmp policy: never /tmp).
#
# Usage: toolathlon_agentenv_images.sh [task ...]   (default: all replay_class=clean)
#   FORCE=1  rebuild + repush tasks already present in the registry
set -euo pipefail

REPO=/home/zzh/agentvfs-public
REG=$REPO/benchmarks/toolathlon-gen/toolathlon-tasks.json
# 5000 is the OSWorld docker VM's own server port — registry rides 5050
PORT=5050
STAGE_ROOT=/mnt/disk/tmp/toolathlon-agentenv-images

BASE=$(python3 -c "import json; print(json.load(open('$REG'))['image'])")
TAG=${BASE##*:}   # per-task images reuse the base image's tag (20260909)

if [ "$#" -gt 0 ]; then
  TASKS=("$@")
else
  mapfile -t TASKS < <(python3 -c "
import json
for t, v in sorted(json.load(open('$REG'))['tasks'].items()):
    if v['replay_class'] == 'clean':
        print(t)")
fi

# the shared base must exist locally (docker build resolves FROM here; it
# would otherwise try docker.io and fail)
docker image inspect "$BASE" >/dev/null 2>&1 || {
  echo "FATAL: local base image $BASE missing — build it: docker build -f benchmarks/toolathlon-gen/Dockerfile.agentstate -t $BASE benchmarks/toolathlon-gen/" >&2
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
  # skip-check below would spuriously rebuild everything
  for _ in $(seq 1 30); do
    curl -sf "http://localhost:$PORT/v2/" >/dev/null && break
    sleep 1
  done
fi

mkdir -p "$STAGE_ROOT"
BUILT=0; SKIPPED=0; FAILED=0
for t in "${TASKS[@]}"; do
  image=localhost:$PORT/toolathlon-ta-$t:$TAG
  if [ "${FORCE:-0}" != 1 ] \
     && curl -sf "http://localhost:$PORT/v2/toolathlon-ta-$t/tags/list" | grep -q "\"$TAG\""; then
    echo "[ta-agentenv] $t already in registry: $image (FORCE=1 to rebuild)"
    SKIPPED=$((SKIPPED+1))
    continue
  fi
  echo "[ta-agentenv] building $t -> $image"
  stage=$STAGE_ROOT/$t
  rm -rf "$stage"
  mkdir -p "$stage"
  if ! ( python3 "$REPO/benchmarks/toolathlon-gen/seed_workspace.py" "$t" --out "$stage/workspace" \
      && printf 'FROM %s\nCOPY workspace/ /workspace/\n' "$BASE" > "$stage/Dockerfile" \
      && docker build -t "$image" "$stage" \
      && docker push "$image" ); then
    echo "[ta-agentenv] FAILED $t (see output above)" >&2
    FAILED=$((FAILED+1))
    continue
  fi
  echo "[ta-agentenv] pushed $image"
  BUILT=$((BUILT+1))
done

echo "[ta-agentenv] summary: built $BUILT, skipped $SKIPPED, failed $FAILED (of ${#TASKS[@]} tasks)"
[ "$FAILED" -eq 0 ]
