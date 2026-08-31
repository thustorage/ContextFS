#!/usr/bin/env bash
# p92 consumer sweep — the DAX default-ON flip certification (§4ce):
# the knob's fs-arm default flipped to ON (owner call 2026-08-31). The p91
# one-kernel work (§4cd) already certified the DAX+compound combination, so
# this sweep proves (a) the ZERO-ENV posture now engages BOTH mechanisms and
# stays green, and (b) AGENTVFS_FC_DAX=0 still opts out (zero engagement).
#
# Components (serial; each skips completed cells):
#   1. fsdig8 reset + fanout, env -u AGENTVFS_FC_DAX (the flip under test)
#      + census: oracles green, SHMEM_MAPs > 0 (DAX engaged BY DEFAULT),
#      compound_ro > 0 (the p91 combination kept), zero failed verbs.
#   1b. one linear opt-out control (AGENTVFS_FC_DAX=0): zero SHMEM_MAPs.
#   2. gate25 cross-host (default posture — the block arm stays DAX-inert).
#   3. p27 redirect-rename (default posture).
#   4. gate24 block-hybrid 6/6 (default posture).
# gate13 is NOT re-run: the guest kernel is untouched since p91's 14/14.
#
# Usage: bash scripts/spike/p92-dax-default-sweep.sh
# Host must be otherwise idle (the AgentENV resident pool is excluded per
# the p80 convention).
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$REPO/benchmarks/agent-state"
TAG="${P92_TAG:-p92-daxdef}"

wait_clear() {
  # Component teardowns reap asynchronously — wait until the host is
  # actually clear; fail loudly after 120 s. The resident AgentENV server's
  # warm pool lives under /aenv/ and is not ours (p80 convention).
  for _ in $(seq 1 240); do
    if ! pgrep -af 'firecracker|nydusd|memsnap' | grep -v '/aenv/' | grep -q .; then
      return 0
    fi
    sleep 0.5
  done
  echo "processes still alive after 120 s" >&2
  return 1
}

wait_clear

echo "== [$TAG] 1. fsdig8 reset + fanout, env -u AGENTVFS_FC_DAX (census armed)"
for shape in reset fanout; do
  cell="$REPO/out/$TAG-cert/$shape"
  if [ ! -f "$cell"/*/run/rc-validation.json ]; then
    env -u AGENTVFS_FC_DAX AGENTVFS_FC_CENSUS=1 python3 harness.py \
      --adapter agentvfs-fc --instance fsdig8__pytest-5631 --shape "$shape" \
      --out-dir "$cell" >/dev/null
  fi
  python3 - "$cell" <<'EOF'
import glob, json, sys
cell = sys.argv[1]
rc = json.load(open(glob.glob(f"{cell}/*/run/rc-validation.json")[0]))
shmem = 0
for f in glob.glob(f"{cell}/**/nydusd*.log", recursive=True):
    shmem += sum(1 for line in open(f, errors="replace") if "SHMEM_MAP" in line)
compound = overlay_mb = base_mb = 0
lifetimes = 0
for f in glob.glob(f"{cell}/**/census-fs-*.jsonl", recursive=True):
    last = None
    for line in open(f):
        try: o = json.loads(line)
        except json.JSONDecodeError: continue
        if o.get("type") == "snap": last = o
    if last:
        lifetimes += 1
        compound += last.get("fs", {}).get("compound_ro", [0])[0]
        st = last.get("stages", {})
        overlay_mb += st.get("read.overlay_bytes", [0,0,0,0])[3] / 1048576
        base_mb += st.get("read.base_bytes", [0,0,0,0])[3] / 1048576
print(f"  {cell.split('/')[-1]}: rc_ok={rc['completeness']['ok']} "
      f"unexpected={len(rc['unexpected'])} shmem_maps={shmem} "
      f"compound_ro={compound} overlay_mb={overlay_mb:.1f} base_mb={base_mb:.1f} "
      f"lifetimes={lifetimes}")
# p91 lesson: a failed verb never trips rc-validation (the parent completes
# its steps either way) — count them explicitly.
vd = glob.glob(f"{cell}/*/verbs-detail.jsonl")
failed = 0
for f in vd:
    for line in open(f):
        try: o = json.loads(line)
        except json.JSONDecodeError: continue
        if o.get("status") == "failed": failed += 1
if failed:
    print(f"  *** {failed} FAILED verbs — the cell is NOT clean")
    sys.exit(1)
# The flip's engagement proof: the ZERO-ENV posture must engage BOTH
# mechanisms (DAX window + compound opcode).
if shmem == 0:
    print("  *** zero SHMEM_MAPs on the zero-env posture — the flip did NOT engage DAX")
    sys.exit(1)
if compound == 0:
    print("  *** zero compound_ro on the zero-env posture — the flip lost the compound win")
    sys.exit(1)
EOF
done

echo "== [$TAG] 1b. opt-out control: AGENTVFS_FC_DAX=0 linear (zero SHMEM_MAPs expected)"
cell="$REPO/out/$TAG-cert/off-control"
if [ ! -f "$cell"/*/run/rc-validation.json ]; then
  env AGENTVFS_FC_CENSUS=1 AGENTVFS_FC_DAX=0 python3 harness.py \
    --adapter agentvfs-fc --instance fsdig8__pytest-5631 --shape linear \
    --out-dir "$cell" >/dev/null
fi
python3 - "$cell" <<'EOF'
import glob, json, sys
cell = sys.argv[1]
rc = json.load(open(glob.glob(f"{cell}/*/run/rc-validation.json")[0]))
shmem = 0
for f in glob.glob(f"{cell}/**/nydusd*.log", recursive=True):
    shmem += sum(1 for line in open(f, errors="replace") if "SHMEM_MAP" in line)
print(f"  off-control: rc_ok={rc['completeness']['ok']} "
      f"unexpected={len(rc['unexpected'])} shmem_maps={shmem}")
if shmem != 0:
    print("  *** SHMEM_MAPs on the opt-out arm — AGENTVFS_FC_DAX=0 no longer disengages")
    sys.exit(1)
EOF

echo "== [$TAG] 2. gate25 cross-host (default posture)"
wait_clear
OUT=/mnt/disk/agentstate/gate25-$TAG bash "$REPO/scripts/gate25-cross-host.sh" 2>&1 | tail -3

echo "== [$TAG] 3. p27 redirect-rename (default posture)"
wait_clear
OUT=/mnt/disk/agentstate/p27-$TAG bash "$REPO/scripts/spike/p27-redirect-rename.sh" 2>&1 | tail -3

echo "== [$TAG] 4. gate24 block-hybrid (default posture)"
wait_clear
OUT=/mnt/disk/agentstate/gate24-$TAG bash "$REPO/scripts/gate24-block-hybrid.sh" 2>&1 | grep -E 'GATE24_(SUMMARY|VERDICT)'

echo "== [$TAG] sweep done"
