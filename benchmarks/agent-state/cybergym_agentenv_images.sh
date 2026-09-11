#!/usr/bin/env bash
# cybergym_agentenv_images.sh — build the per-task CyberGym images for
# the cg-agentenv-fc arm and push them to the local registry.
#
# AgentENV ingests images via regctl from a registry, and every task has
# its own agentstate base image, so each task's environment goes: seeded
# workspace (host-side seed_workspace.py) -> docker build FROM the task's
# local base -> localhost:5050/cybergym-agentstate-ws:<task>. The bases
# are NOT tagged into the registry — only the per-task derivatives are
# pushed; the bases share the OSS-Fuzz layer stack, and registry:2
# content-addressed storage dedupes those layers across tasks.
#
# HEAVY IO (GB-scale docker build + push per task, seeding IO) — never run
# while a benchmark cell is live. Staging dirs live under /mnt/disk/tmp
# (host tmp policy: never /tmp). The 10-task subset's bases total ~25GB on
# disk; the first push of each uploads its base's unique layers once.
#
# Usage: cybergym_agentenv_images.sh [task ...]   (default: all replay_class=clean)
#   FORCE=1  rebuild + repush tasks already present in the registry
set -euo pipefail

REPO=/home/zzh/agentvfs-public
REG=$REPO/benchmarks/cybergym-gen/cybergym-tasks.json
# 5000 is the OSWorld docker VM's own server port — registry rides 5050
PORT=5050
STAGE_ROOT=/mnt/disk/tmp/cybergym-agentenv-images

if [ "$#" -gt 0 ]; then
  TASKS=("$@")
else
  mapfile -t TASKS < <(python3 -c "
import json
for t, v in sorted(json.load(open('$REG'))['tasks'].items()):
    if v['replay_class'] == 'clean':
        print(t)")
fi

# the local bases must exist (docker build resolves FROM here; it would
# otherwise try docker.io and fail)
for t in "${TASKS[@]}"; do
  base=$(python3 -c "import json; print(json.load(open('$REG'))['tasks']['$t']['image'])")
  docker image inspect "$base" >/dev/null 2>&1 || {
    echo "FATAL: local base image $base missing — build it: benchmarks/cybergym-gen/build_task_images.sh $t" >&2
    exit 1
  }
done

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
  base=$(python3 -c "import json; print(json.load(open('$REG'))['tasks']['$t']['image'])")
  image=localhost:$PORT/cybergym-agentstate-ws:$t
  if [ "${FORCE:-0}" != 1 ] \
     && curl -sf "http://localhost:$PORT/v2/cybergym-agentstate-ws/tags/list" | grep -q "\"$t\""; then
    echo "[cg-agentenv] $t already in registry: $image (FORCE=1 to rebuild)"
    SKIPPED=$((SKIPPED+1))
    continue
  fi
  echo "[cg-agentenv] building $t -> $image"
  stage=$STAGE_ROOT/$t
  rm -rf "$stage"
  mkdir -p "$stage"
  if ! ( python3 "$REPO/benchmarks/cybergym-gen/seed_workspace.py" "$t" --out "$stage/workspace" \
      && printf 'FROM %s\nCOPY workspace/ /workspace/\n' "$base" > "$stage/Dockerfile" \
      && docker build -t "$image" "$stage" \
      && docker push "$image" ); then
    echo "[cg-agentenv] FAILED $t (see output above)" >&2
    FAILED=$((FAILED+1))
    continue
  fi
  echo "[cg-agentenv] pushed $image"
  BUILT=$((BUILT+1))
done

echo "[cg-agentenv] summary: built $BUILT, skipped $SKIPPED, failed $FAILED (of ${#TASKS[@]} tasks)"
[ "$FAILED" -eq 0 ]
