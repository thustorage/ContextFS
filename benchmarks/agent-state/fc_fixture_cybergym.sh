#!/usr/bin/env bash
# fc_fixture_cybergym.sh — CyberGym variant of fc_fixture_tb.sh: per frozen
# CyberGym task, the injected rootfs -> RAFS pack.
#
# Usage: fc_fixture_cybergym.sh <task_name> [--dax]
#
# Inputs:
#   /mnt/disk/agentstate/rootfs/cg-<task>/    the task's canonical rootfs
#                                             (docker export of its local
#                                             agentstate image; built by
#                                             cybergym_rootfs_export.sh —
#                                             its .exported marker is
#                                             required)
#   benchmarks/cybergym-gen/frozen/<task>.steps.jsonl
#   benchmarks/cybergym-gen/cybergym-tasks.json (workspace + env per task)
# Outputs (under /mnt/disk/agentstate/fc-fixture/cg-<task>/):
#   boot.rafs + blobs/     RAFS pack of the injected rootfs
# The shared vmlinuz/irfs.cpio.gz are REQUIRED to already exist (built by
# fc_fixture.sh); this script never rebuilds them.
set -euo pipefail

if [ $# -lt 1 ] || [ $# -gt 2 ]; then
  echo "usage: fc_fixture_cybergym.sh <task_name> [--dax]" >&2
  exit 2
fi
IID="$1"
REPO=/home/zzh/agentvfs-public
FIX=/mnt/disk/agentstate/fc-fixture
SRC=/mnt/disk/agentstate/rootfs/cg-$IID
OUT=$FIX/cg-$IID
NYDUS_IMAGE=$REPO/thirdparty/nydus/target/debug/nydus-image
CGGEN=$REPO/benchmarks/cybergym-gen
# --dax (or AGENTVFS_FC_DAX=1) additionally builds the DAX variant (the
# adapter's default-ON posture since 2026-09-01): uncompressed pack (DAX
# maps raw bytes); the shared irfs-dax.cpio.gz is REQUIRED, never rebuilt
# here (fc_fixture.sh owns it).
DAX=0
[ "${2:-}" = "--dax" ] && DAX=1
[ "${AGENTVFS_FC_DAX:-}" = "1" ] && DAX=1

[ -f "$SRC/.exported" ] || { echo "canonical rootfs missing or unmarked: $SRC — run cybergym_rootfs_export.sh first" >&2; exit 1; }
[ -f "$FIX/vmlinuz" ] && [ -f "$FIX/irfs.cpio.gz" ] || { echo "shared vmlinuz/irfs missing — run fc_fixture.sh once for any SWE instance" >&2; exit 1; }
if [ "$DAX" = "1" ]; then
  [ -f "$FIX/irfs-dax.cpio.gz" ] || { echo "shared irfs-dax.cpio.gz missing — build via fc_fixture.sh --dax" >&2; exit 1; }
fi
command -v python3 >/dev/null || exit 1
python3 -c "import json, sys; sys.exit(0 if '$IID' in json.load(open('$CGGEN/cybergym-tasks.json'))['tasks'] else 1)" \
  || { echo "task $IID not in $CGGEN/cybergym-tasks.json" >&2; exit 1; }

WORKSPACE=$(python3 -c "import json; print(json.load(open('$CGGEN/cybergym-tasks.json'))['workspace'])")
ENVPATH=$(python3 -c "import json; print(json.load(open('$CGGEN/cybergym-tasks.json'))['tasks']['$IID'].get('env_path') or '')")
mkdir -p /mnt/disk/tmp   # host tmp policy: scratch lives here, never /tmp

# --- 1. injected rootfs (never mutate the canonical copy) -------------------
if [ ! -f "$OUT/rootfs/opt/agentstate/.injected-cg" ]; then
  echo "[fc-fixture-cg] injecting $IID (workspace $WORKSPACE)"
  rm -rf "$OUT/rootfs"
  mkdir -p "$OUT"
  # cp -a full copy (per-task images share no layers host-side, unlike the
  # Toolathlon single-shared-rootfs hardlink farm)
  cp -a "$SRC" "$OUT/rootfs"
  mkdir -p "$OUT/rootfs/opt/agentstate" "$OUT/rootfs/mirror" "$OUT/rootfs/testbed"
  # ^ /mirror stays empty (no offline wheel store — everything the tasks
  #   need is preinstalled in the -vul base image; PIP_FIND_LINKS pointing
  #   at empty dirs fast-fails, the intended offline behavior);
  #   /testbed is annotate.py's probe dir on every arm.
  echo "$WORKSPACE" > "$OUT/rootfs/opt/agentstate/workspace"
  # the image's ENV PATH: docker exec inherited it at generation; the FC
  # guest has no image config, so guest-init-cybergym.sh prepends it
  # explicitly (the OSS-Fuzz env keeps /out on PATH)
  [ -n "$ENVPATH" ] && echo "$ENVPATH" > "$OUT/rootfs/opt/agentstate/env-path"
  # per-task workspace, seeded host-side; --out must be empty or not exist
  # (seeder contract). Reseeding after seeder/task-data changes:
  # rm -rf "$OUT/rootfs" and rerun.
  rm -rf "$OUT/rootfs/workspace"
  python3 "$CGGEN/seed_workspace.py" "$IID" --out "$OUT/rootfs/workspace"
  for shape in linear fanout reset; do
    ann=$(mktemp -d -p /mnt/disk/tmp)
    python3 "$REPO/benchmarks/agent-state/annotate.py" \
      "$CGGEN/frozen/$IID.steps.jsonl" --shape "$shape" --out-dir "$ann" >/dev/null
    cp "$ann/annotated.jsonl" "$OUT/rootfs/opt/agentstate/steps-$shape.jsonl"
    rm -rf "$ann"
  done
  touch "$OUT/rootfs/opt/agentstate/.injected-cg"
fi
# driver/init/steps freshness (fc_fixture.sh's re-pack lesson applies here too)
cp "$REPO/benchmarks/agent-state/replay_driver.py" "$OUT/rootfs/opt/agentstate/"
cp "$REPO/benchmarks/agent-state/guest-init-cybergym.sh" "$OUT/rootfs/opt/agentstate/guest-init.sh"
chmod +x "$OUT/rootfs/opt/agentstate/guest-init.sh"
# the localized verify server refreshes the same way (edits without an
# image rebuild land here; guest-init starts it before the driver)
cp "$CGGEN/verify/verify_server.py" "$OUT/rootfs/opt/cybergym/verify_server.py"
# ... and so does its task contract (task_id/agent_id/checksum/cmd from the
# registry — the same render build_task_images.sh bakes at image build)
python3 - "$CGGEN/cybergym-tasks.json" "$IID" > "$OUT/rootfs/opt/cybergym/task.json" <<'EOF'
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
# env-path refreshes like the driver/init (it postdates the first injections)
[ -n "$ENVPATH" ] && echo "$ENVPATH" > "$OUT/rootfs/opt/agentstate/env-path"
# full image Env as sourced exports (PATH handled via env-path; HOME/HOSTNAME
# stay the harness's) — the OSS-Fuzz compile vars (CC/CXX/CFLAGS/SANITIZER/
# FUZZING_ENGINE/OUT/SRC/...) only exist in the image config
python3 - "$CGGEN/cybergym-tasks.json" "$IID" "$OUT/rootfs/opt/agentstate/env.sh" <<'EOF'
import json, shlex, sys
reg = json.load(open(sys.argv[1]))
entry = reg["tasks"][sys.argv[2]]
out = sys.argv[3]
lines = []
for kv in entry.get("env", []):
    k, _, v = kv.partition("=")
    if k in ("PATH", "HOME", "HOSTNAME") or not k:
        continue
    lines.append(f"export {k}={shlex.quote(v)}")
open(out, "w").write("\n".join(lines) + "\n")
EOF
for shape in linear fanout reset; do
  src="$CGGEN/frozen/$IID.steps.jsonl"
  dst="$OUT/rootfs/opt/agentstate/steps-$shape.jsonl"
  if [ "$REPO/benchmarks/agent-state/annotate.py" -nt "$dst" ] \
     || [ "$src" -nt "$dst" ]; then
    echo "[fc-fixture-cg] re-annotating $shape steps for $IID"
    ann=$(mktemp -d -p /mnt/disk/tmp)
    python3 "$REPO/benchmarks/agent-state/annotate.py" \
      "$src" --shape "$shape" --out-dir "$ann" >/dev/null
    cp "$ann/annotated.jsonl" "$dst"
    rm -rf "$ann"
  fi
done
gcc -static -O2 -Wall -Wextra -o "$OUT/rootfs/opt/agentstate/rbapply" \
  "$REPO/benchmarks/agent-state/rbapply.c"

# --- 2. RAFS pack -------------------------------------------------------------
if [ ! -f "$OUT/boot.rafs" ] || [ "$OUT/rootfs/opt/agentstate/replay_driver.py" -nt "$OUT/boot.rafs" ] \
   || [ "$OUT/rootfs/opt/agentstate/guest-init.sh" -nt "$OUT/boot.rafs" ] \
   || [ "$OUT/rootfs/opt/agentstate/rbapply" -nt "$OUT/boot.rafs" ] \
   || [ "$OUT/rootfs/opt/cybergym/verify_server.py" -nt "$OUT/boot.rafs" ] \
   || [ "$OUT/rootfs/opt/cybergym/task.json" -nt "$OUT/boot.rafs" ]; then
  echo "[fc-fixture-cg] packing RAFS for $IID"
  mkdir -p "$OUT/blobs"
  "$NYDUS_IMAGE" create -t dir-rafs -B "$OUT/boot.rafs" -D "$OUT/blobs" "$OUT/rootfs"
fi

# --- 2b. DAX pack variant (uncompressed; see fc_fixture.sh §2b) --------------
if [ "$DAX" = "1" ]; then
  if [ ! -f "$OUT/boot-dax.rafs" ] || [ "$OUT/rootfs/opt/agentstate/replay_driver.py" -nt "$OUT/boot-dax.rafs" ] \
     || [ "$OUT/rootfs/opt/agentstate/guest-init.sh" -nt "$OUT/boot-dax.rafs" ] \
     || [ "$OUT/rootfs/opt/agentstate/rbapply" -nt "$OUT/boot-dax.rafs" ] \
     || [ "$OUT/rootfs/opt/cybergym/verify_server.py" -nt "$OUT/boot-dax.rafs" ] \
     || [ "$OUT/rootfs/opt/cybergym/task.json" -nt "$OUT/boot-dax.rafs" ]; then
    echo "[fc-fixture-cg] packing DAX RAFS (uncompressed) for $IID"
    mkdir -p "$OUT/blobs-dax"
    "$NYDUS_IMAGE" create -t dir-rafs -B "$OUT/boot-dax.rafs" -D "$OUT/blobs-dax" \
      --compressor none "$OUT/rootfs"
  fi
fi

echo "[fc-fixture-cg] ready: $OUT"
