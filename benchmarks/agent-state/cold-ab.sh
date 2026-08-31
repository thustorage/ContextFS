#!/usr/bin/env bash
# Cold-touch DAX A/B (baselines-config.md §4g follow-up).
#
# fsdig8 = the fsdig7 fs-heavy dig with a guest `drop_caches` step before
# each fs-heavy step, so both arms re-read post-drop: the off arm pays
# per-page FUSE round trips, the on arm re-faults marked files straight
# from the DAX window. 3+3 interleaved (the §4f single-run-noise rule:
# this host's cells are unreliable for <30% effects without interleaving).
#
# Usage: OUT=<dir> bash benchmarks/agent-state/cold-ab.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

OUT="${OUT:-$(cd "$(dirname "$0")" && pwd)/out/p13-dax-cold-ab}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"   # absolutize before the cd below
cd "$(dirname "$0")"

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

for i in 1 2 3; do
  AGENTVFS_FC_DAX=1 python3 harness.py --adapter agentvfs-fc \
    --instance fsdig8__pytest-5631 --shape linear --out-dir "$OUT/on-$i"
  # pinned OFF — since the p92 flip (§4ce) the fs-arm default is DAX-on,
  # so an unpinned "off" arm would engage the window
  AGENTVFS_FC_DAX=0 python3 harness.py --adapter agentvfs-fc \
    --instance fsdig8__pytest-5631 --shape linear --out-dir "$OUT/off-$i"
done
