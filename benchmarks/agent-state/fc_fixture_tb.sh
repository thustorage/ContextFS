#!/usr/bin/env bash
# fc_fixture_tb.sh — terminal-bench variant of fc_fixture.sh: per frozen
# terminal-bench task, the injected rootfs -> RAFS pack.
#
# Usage: fc_fixture_tb.sh <task_name>
#
# Inputs:
#   /mnt/disk/agentstate/rootfs/tb-<task>/    canonical rootfs (docker export
#                                             of the task's prebuilt env image;
#                                             built by tb_rootfs_export.sh)
#   benchmarks/terminal-bench-gen/frozen/<task>.steps.jsonl
#   benchmarks/terminal-bench-gen/tb-tasks.json (workspace per task)
# Outputs (under /mnt/disk/agentstate/fc-fixture/tb-<task>/):
#   boot.rafs + blobs/     RAFS pack of the injected rootfs
# The shared vmlinuz/irfs.cpio.gz are REQUIRED to already exist (built by
# fc_fixture.sh); this script never rebuilds them.
set -euo pipefail

IID="$1"
REPO=/home/zzh/agentvfs-public
FIX=/mnt/disk/agentstate/fc-fixture
SRC=/mnt/disk/agentstate/rootfs/tb-$IID
OUT=$FIX/tb-$IID
NYDUS_IMAGE=$REPO/thirdparty/nydus/target/debug/nydus-image
TBGEN=$REPO/benchmarks/terminal-bench-gen
# --dax (or AGENTVFS_FC_DAX=1) additionally builds the DAX variant (the
# adapter's default-ON posture since 2026-09-01): uncompressed pack (DAX
# maps raw bytes); the shared irfs-dax.cpio.gz is REQUIRED, never rebuilt
# here (fc_fixture.sh owns it).
DAX=0
[ "${2:-}" = "--dax" ] && DAX=1
[ "${AGENTVFS_FC_DAX:-}" = "1" ] && DAX=1

[ -d "$SRC" ] || { echo "canonical rootfs missing: $SRC — run tb_rootfs_export.sh first" >&2; exit 1; }
[ -f "$FIX/vmlinuz" ] && [ -f "$FIX/irfs.cpio.gz" ] || { echo "shared vmlinuz/irfs missing — run fc_fixture.sh once for any SWE instance" >&2; exit 1; }
if [ "$DAX" = "1" ]; then
  [ -f "$FIX/irfs-dax.cpio.gz" ] || { echo "shared irfs-dax.cpio.gz missing — build via fc_fixture.sh --dax" >&2; exit 1; }
fi
command -v python3 >/dev/null || exit 1

WORKSPACE=$(python3 -c "import json; print(json.load(open('$TBGEN/tb-tasks.json'))['$IID']['workspace'])")
ENVPATH=$(python3 -c "import json; print(json.load(open('$TBGEN/tb-tasks.json'))['$IID'].get('env_path') or '')")

# --- 1. injected rootfs (never mutate the canonical copy) -------------------
if [ ! -f "$OUT/rootfs/opt/agentstate/.injected-tb" ]; then
  echo "[fc-fixture-tb] injecting $IID (workspace $WORKSPACE)"
  rm -rf "$OUT/rootfs"
  mkdir -p "$OUT"
  cp -a "$SRC" "$OUT/rootfs"
  mkdir -p "$OUT/rootfs/opt/agentstate" "$OUT/rootfs/mirror" "$OUT/rootfs/testbed"
  # ^ /mirror stays empty (no offline wheel store for TB yet — PIP_FIND_LINKS
  #   pointing at empty dirs fast-fails, the intended offline behavior);
  #   /testbed is annotate.py's probe dir on every arm.
  echo "$WORKSPACE" > "$OUT/rootfs/opt/agentstate/workspace"
  # the image's ENV PATH: docker exec inherited it at generation; the FC
  # guest has no image config, so guest-init-tb.sh prepends it explicitly
  # (venvs like /opt/biped-env/bin, /opt/venv/bin, /opt/conda/bin live only
  # there — the biped/roy boot failures, 2026-09-08)
  [ -n "$ENVPATH" ] && echo "$ENVPATH" > "$OUT/rootfs/opt/agentstate/env-path"
  for shape in linear fanout reset; do
    ann=$(mktemp -d)
    python3 "$REPO/benchmarks/agent-state/annotate.py" \
      "$TBGEN/frozen/$IID.steps.jsonl" --shape "$shape" --out-dir "$ann" >/dev/null
    cp "$ann/annotated.jsonl" "$OUT/rootfs/opt/agentstate/steps-$shape.jsonl"
    rm -rf "$ann"
  done
  touch "$OUT/rootfs/opt/agentstate/.injected-tb"
fi
# driver/init/steps freshness (fc_fixture.sh's re-pack lesson applies here too)
cp "$REPO/benchmarks/agent-state/replay_driver.py" "$OUT/rootfs/opt/agentstate/"
cp "$REPO/benchmarks/agent-state/guest-init-tb.sh" "$OUT/rootfs/opt/agentstate/guest-init.sh"
chmod +x "$OUT/rootfs/opt/agentstate/guest-init.sh"
# env-path refreshes like the driver/init (it postdates the first injections)
[ -n "$ENVPATH" ] && echo "$ENVPATH" > "$OUT/rootfs/opt/agentstate/env-path"
# full image Env as sourced exports (PATH handled via env-path; HOME/HOSTNAME
# stay the harness's) — PYTHONPATH et al. only exist in the image config
# (freecad-impeller's FreeCAD import failed without it, 2026-09-08)
python3 - "$TBGEN/tb-tasks.json" "$IID" "$OUT/rootfs/opt/agentstate/env.sh" <<'EOF'
import json, shlex, sys
reg = json.load(open(sys.argv[1]))
task = sys.argv[2]
out = sys.argv[3]
lines = []
for kv in reg[task].get("env", []):
    k, _, v = kv.partition("=")
    if k in ("PATH", "HOME", "HOSTNAME") or not k:
        continue
    lines.append(f"export {k}={shlex.quote(v)}")
open(out, "w").write("\n".join(lines) + "\n")
EOF
for shape in linear fanout reset; do
  src="$TBGEN/frozen/$IID.steps.jsonl"
  dst="$OUT/rootfs/opt/agentstate/steps-$shape.jsonl"
  if [ "$REPO/benchmarks/agent-state/annotate.py" -nt "$dst" ] \
     || [ "$src" -nt "$dst" ]; then
    echo "[fc-fixture-tb] re-annotating $shape steps for $IID"
    ann=$(mktemp -d)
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
   || [ "$OUT/rootfs/opt/agentstate/rbapply" -nt "$OUT/boot.rafs" ]; then
  echo "[fc-fixture-tb] packing RAFS for $IID"
  mkdir -p "$OUT/blobs"
  "$NYDUS_IMAGE" create -t dir-rafs -B "$OUT/boot.rafs" -D "$OUT/blobs" "$OUT/rootfs"
fi

# --- 2b. DAX pack variant (uncompressed; see fc_fixture.sh §2b) --------------
if [ "$DAX" = "1" ]; then
  if [ ! -f "$OUT/boot-dax.rafs" ] || [ "$OUT/rootfs/opt/agentstate/replay_driver.py" -nt "$OUT/boot-dax.rafs" ] \
     || [ "$OUT/rootfs/opt/agentstate/guest-init.sh" -nt "$OUT/boot-dax.rafs" ] \
     || [ "$OUT/rootfs/opt/agentstate/rbapply" -nt "$OUT/boot-dax.rafs" ]; then
    echo "[fc-fixture-tb] packing DAX RAFS (uncompressed) for $IID"
    mkdir -p "$OUT/blobs-dax"
    "$NYDUS_IMAGE" create -t dir-rafs -B "$OUT/boot-dax.rafs" -D "$OUT/blobs-dax" \
      --compressor none "$OUT/rootfs"
  fi
fi

echo "[fc-fixture-tb] ready: $OUT"
