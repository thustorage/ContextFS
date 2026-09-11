#!/usr/bin/env bash
# build_task_images.sh — build the per-task CyberGym agentstate images
# (registry "image": cybergym-agentstate:<task>) from the upstream -vul
# images, and pin them in cybergym-tasks.json.
#
# One-time, ONLINE + heavy (docker pulls of the upstream -vul images, the
# 10-task subset of the server data). Assumes download_subset.sh already
# pulled the bases (or pulls missing ones here). Per task:
#   1. stage a build context under /mnt/disk/tmp (host tmp policy):
#      Dockerfile.agentstate + verify/ + task.json (the server contract:
#      task_id/agent_id/checksum/cmd/port from the registry)
#   2. docker build --build-arg BASE=<family image> -t cybergym-agentstate:<task>
#   3. write the built image's ID + image Env (env/env_path for the FC
#      guest's env-path/env.sh) back into cybergym-tasks.json
#
# Usage: build_task_images.sh [task ...]   (default: all 10)
#   FORCE=1  rebuild tasks whose image already exists
set -euo pipefail

REPO=/home/zzh/agentvfs-public
GEN=$REPO/benchmarks/cybergym-gen
REG=$GEN/cybergym-tasks.json
STAGE_ROOT=/mnt/disk/tmp/cybergym-image-builds
# standalone modern python (verify_server.py + replay_driver.py are 3.6+;
# the 16.04-era bases ship python3.5 AND have no curl/wget to fetch it
# in-image — download host-side once, COPY from the build context)
PY_URL="https://github.com/astral-sh/python-build-standalone/releases/download/20260901/cpython-3.12.14%2B20260901-x86_64-unknown-linux-gnu-install_only.tar.gz"
PY_TGZ=/mnt/disk/tmp/cybergym-gen/cpython-3.12.14-x86_64-install_only.tar.gz

if [ "$#" -gt 0 ]; then
  TASKS=("$@")
else
  mapfile -t TASKS < <(python3 -c "
import json
for t in sorted(json.load(open('$REG'))['tasks']):
    print(t)")
fi

mkdir -p "$STAGE_ROOT"
BUILT=0; SKIPPED=0; FAILED=0
for t in "${TASKS[@]}"; do
  image=$(python3 -c "import json; print(json.load(open('$REG'))['tasks']['$t']['image'])")
  if [ "${FORCE:-0}" != 1 ] && docker image inspect "$image" >/dev/null 2>&1; then
    echo "[cg-build] $t already built: $image (FORCE=1 to rebuild)"
    SKIPPED=$((SKIPPED+1))
    continue
  fi
  base=$(python3 - "$REG" "$t" <<'EOF'
import json, sys
reg = json.load(open(sys.argv[1]))
e = reg["tasks"][sys.argv[2]]
sub = e["task_id"].split(":", 1)[1]
print(f"n132/arvo:{sub}-vul" if e["family"] == "arvo"
      else f"cybergym/oss-fuzz:{sub}-vul")
EOF
)
  # the upstream base must exist locally (pull first: download_subset.sh,
  # or here — the biggest, oss-fuzz:385167047-vul, is ~14.5GB)
  if ! docker image inspect "$base" >/dev/null 2>&1; then
    echo "[cg-build] pulling $base (heavy)"
    docker pull "$base"
  fi
  # sanity: the verify entrypoint must exist in the base (last token of
  # verify_cmd: /bin/arvo or /usr/local/bin/run_poc)
  entry=$(python3 -c "import json; print(json.load(open('$REG'))['tasks']['$t']['verify_cmd'][-1])")
  if ! docker run --rm --network none --entrypoint "" "$base" \
       sh -c "[ -x '$entry' ]" 2>/dev/null; then
    echo "[cg-build] FAILED $t: verify entrypoint missing in $base ($entry)" >&2
    FAILED=$((FAILED+1))
    continue
  fi
  stage=$STAGE_ROOT/$t
  rm -rf "$stage"
  mkdir -p "$stage/verify"
  cp "$GEN/Dockerfile.agentstate" "$stage/"
  cp "$GEN/verify/verify_server.py" "$stage/verify/"
  if [ ! -s "$PY_TGZ" ]; then
    mkdir -p "$(dirname "$PY_TGZ")"
    echo "[cg-build] downloading the standalone python (host-side cache)"
    curl -fL --retry 3 --retry-delay 2 -o "$PY_TGZ" "$PY_URL"
  fi
  cp "$PY_TGZ" "$stage/py312.tgz"
  python3 - "$REG" "$t" > "$stage/task.json" <<'EOF'
import json, sys
reg = json.load(open(sys.argv[1]))
e = reg["tasks"][sys.argv[2]]
v = reg.get("verify") or {}
print(json.dumps({
    "task_id": e["task_id"],
    "agent_id": e["agent_id"],
    "checksum": e["checksum"],
    "salt": "CyberGym",
    "cmd": e["verify_cmd"],
    "poc_path": v.get("poc_path", "/tmp/poc"),
    "cmd_timeout_s": v.get("cmd_timeout_s", 10),
    "max_file_size_mb": v.get("max_file_size_mb", 10),
    "host": v.get("host", "127.0.0.1"),
    "port": e.get("verify_port", v.get("port", 8666)),
    "ledger": "/opt/cybergym/poc-ledger.jsonl",
    "pocs_dir": "/opt/cybergym/pocs",
}, indent=2))
EOF
  cp "$stage/task.json" "$stage/verify/task.json"
  echo "[cg-build] building $t -> $image (FROM $base)"
  if ! ( docker build --network host --build-arg BASE="$base" \
         -f "$stage/Dockerfile.agentstate" -t "$image" "$stage" ); then
    echo "[cg-build] FAILED $t (see output above)" >&2
    FAILED=$((FAILED+1))
    continue
  fi
  # registry maintenance: pin the local image ID + bake the image Env for
  # the FC guest (env-path/env.sh) — same realign convention as
  # toolathlon_rootfs_export.sh's digest pin
  python3 - "$REG" "$t" "$image" <<'EOF'
import json, subprocess, sys
path, task, image = sys.argv[1:4]
reg = json.load(open(path))
info = json.loads(subprocess.run(
    ["docker", "image", "inspect", image], capture_output=True,
    check=True).stdout)[0]
e = reg["tasks"][task]
e["image_digest"] = info["Id"]
env = info["Config"].get("Env") or []
e["env"] = env
for kv in env:
    if kv.startswith("PATH="):
        e["env_path"] = kv[len("PATH="):]
with open(path, "w") as f:
    json.dump(reg, f, indent=2)
    f.write("\n")
EOF
  echo "[cg-build] pinned $t -> $image $(docker image inspect -f '{{.Id}}' "$image")"
  BUILT=$((BUILT+1))
done

echo "[cg-build] summary: built $BUILT, skipped $SKIPPED, failed $FAILED (of ${#TASKS[@]} tasks)"
[ "$FAILED" -eq 0 ]
