#!/usr/bin/env bash
# Phase 20-F3 write-heavy decision cell: CAS seekable compression A/B on a
# write-then-cold-read workload (the §4k dig is read-mostly on the
# RAFS-served base, so compressed-record reads on its hot path are thin —
# this variant closes that coverage gap).
#
# Same fsdig8 content, NEW instance fsdig8wr__pytest-5631 (its own fixture —
# the FC trajectory is baked into the image at fc_fixture.sh time), whose
# frozen trajectory gains three steps after the collect step:
#   WR copy:     cp -a /usr/lib /testbed/wrload (~538 MB into the overlay —
#                on the on-arm it lands as cblob/cchunk records)
#   WR readback: drop_caches + a sha256 walk printing WR_READBACK <hash> —
#                cold reads through the compressed store's decode path;
#                the hash is the cross-arm content oracle
#   WR clean:    rm + drop_caches, so the pytest step keeps its cold start
# A/B shape, census, and kill bar as compress-ab.sh (§4k config ±
# AGENTVFS_STORE_ZSTD=1, 3+3 interleaved; kill on pytest-step regression
# past the §4f band; WR-step walls are the new reading).
#
# Usage: OUT=<dir> bash benchmarks/agent-state/compress-wr-ab.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

OUT="${OUT:-$(cd "$(dirname "$0")" && pwd)/out/p20-compress-wr-ab}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"   # absolutize before the cd below
cd "$(dirname "$0")"

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2
  exit 1
fi

for i in 1 2 3; do
  AGENTVFS_FC_CENSUS=1 AGENTVFS_DEFER_FSYNC_MS=50 AGENTVFS_ATTRS_MEMO=1 \
    AGENTVFS_STORE_ZSTD=1 \
    python3 harness.py --adapter agentvfs-fc \
    --instance fsdig8wr__pytest-5631 --shape linear --out-dir "$OUT/on-$i"
  AGENTVFS_FC_CENSUS=1 AGENTVFS_DEFER_FSYNC_MS=50 AGENTVFS_ATTRS_MEMO=1 \
    python3 harness.py --adapter agentvfs-fc \
    --instance fsdig8wr__pytest-5631 --shape linear --out-dir "$OUT/off-$i"
done

echo "compress-wr-ab done -> $OUT"
echo "oracle: grep -h WR_READBACK $OUT/{on,off}-*/fsdig8wr__pytest-5631.agentvfs-fc.linear/run/guest.log | sort -u | wc -l  (want 1)"
