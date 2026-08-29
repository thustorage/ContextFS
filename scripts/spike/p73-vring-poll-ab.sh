#!/usr/bin/env bash
# p73 C A/B — vring adaptive polling (nydusd serve loop knob
# AGENTVFS_VRING_POLL_US; 0 = off). Op counts must be IDENTICAL across arms
# (polling changes only where the serve thread waits); the signal is the
# per-op serve latency (census fs totals) + step walls + the spin/hit
# gauges pricing the host-CPU cost.
#
# fsdig8__pytest-5631 linear, 3+3 interleaved, census armed on BOTH arms.
# Budget: 250 µs (the classic adaptive-poll band; wake latency class is
# single-digit µs — the budget only needs to span the inter-op gap).
#
# Post-flip caveat (2026-08-29, §4bf): re-runs after the p73 B1 flip ride
# the compound kernel + knob in BOTH arms (the script pins neither) —
# internally valid, not wall-comparable to the pre-flip record.
#
# Usage: OUT=<dir> bash scripts/spike/p73-vring-poll-ab.sh
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="${OUT:-$REPO/out/p73-vring-poll-ab}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
cd "$REPO/benchmarks/agent-state"

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

for i in 1 2 3; do
  if [ ! -f "$OUT/on-$i"/*/run/rc-validation.json ]; then
    AGENTVFS_FC_CENSUS=1 AGENTVFS_VRING_POLL_US=250 python3 harness.py \
      --adapter agentvfs-fc --instance fsdig8__pytest-5631 --shape linear \
      --out-dir "$OUT/on-$i"
  fi
  if [ ! -f "$OUT/off-$i"/*/run/rc-validation.json ]; then
    AGENTVFS_FC_CENSUS=1 python3 harness.py \
      --adapter agentvfs-fc --instance fsdig8__pytest-5631 --shape linear \
      --out-dir "$OUT/off-$i"
  fi
done

echo "== p73 C: op parity + serve/wall + poll gauges"
python3 - "$OUT" <<'EOF'
import glob, json, pathlib, statistics, sys
out = pathlib.Path(sys.argv[1])
for arm in ("on", "off"):
    ops_tot, serve_ns, walls, spins, hits = [], 0, [], 0, 0
    for d in sorted(out.glob(f"{arm}-*")):
        s = list(d.glob("*/summary.json"))
        if s: walls.append(json.loads(s[0].read_text())["wall_s"])
        for f in glob.glob(str(d / "**" / "census-fs-*.jsonl"), recursive=True):
            for line in open(f):
                try: o = json.loads(line)
                except json.JSONDecodeError: continue
                if o.get("type") != "snap": continue
                last = o
            if last:
                ops_tot.append(sum(v[0] for v in last["fs"].values()))
                serve_ns += sum(v[1] for v in last["fs"].values())
                st = last.get("stages", {})
                spins += st.get("vring.poll_spin", [0])[0]
                hits += st.get("vring.poll_hit", [0])[0]
    print(f"  {arm}: ops={ops_tot} walls={walls} med={statistics.median(walls):.1f}s "
          f"serve_total={serve_ns/1e9:.2f}s spins={spins} hits={hits}")
EOF
