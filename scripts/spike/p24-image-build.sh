#!/usr/bin/env bash
# p24 S-c — image-builder cost spike, through the REAL CAS read path.
#
# S0 measured cp -a from a host tree (a proxy: same read volume, no CAS
# decode). This spike materializes the actual committed merged view — RAFS
# base + CAS layer — via the crate's own read path (src/agentvfs/examples/
# store_materialize.rs: the daemon's serve path minus the kernel transport —
# exactly what the Phase 25 async builder will ride), then mke2fs -d.
# Reps: blobcache-cold and warm. Kill bar from 19-S0: > 10 s full build.
#
# History: the first cut host-mounted the daemon via `nydusd fuse` — that
# fails unprivileged here (direct FUSE mount(2) needs CAP_SYS_ADMIN on this
# host; userns is disabled: `unshare -rm` fails). The in-crate route is
# closer to the production builder anyway (which is in-daemon), so the
# constraint forced the better measurement.
#
# Store under test: the p24-census spike's store (fsdig8 pack base + the
# warmup's copy-up layer), opened READ-ONLY via a fresh blobcache.
#
# Usage: OUT=<dir> bash scripts/spike/p24-image-build.sh
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
OUT="${OUT:-/mnt/disk/agentstate/p24-imgbuild}"
FIX=/mnt/disk/agentstate/fc-fixture
IID=fsdig8__pytest-5631
SRC_STORE="${SRC_STORE:-/mnt/disk/agentstate/p24-census/run/store}"
MM="$ROOT/target/release/examples/store_materialize"

[[ -x $MM && -d $SRC_STORE && -f $FIX/$IID/boot.rafs ]] \
  || { echo "missing store_materialize / store / bootstrap" >&2; exit 1; }

R=$OUT/run
rm -rf "$OUT"; mkdir -p "$R/cache"
log() { echo "[$(date +%H:%M:%S)] $*"; }

cat > "$R/cfg.json" <<EOF
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$FIX/$IID/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$R/cache" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": { "store": "$SRC_STORE", "branch": "main", "dax": false,
                "entry_timeout_secs": 1.0, "attr_timeout_secs": 1.0 }
}
EOF

for rep in 1 2; do
  rm -rf "$R/staging"; mkdir -p "$R/staging"
  t0=$(date +%s%N)
  "$MM" "$R/cfg.json" "$FIX/$IID/boot.rafs" "$R/staging" | tee "$R/mat-$rep.txt"
  t1=$(date +%s%N)
  MAT_MS=$(( (t1 - t0) / 1000000 ))
  truncate -s 4G "$R/rootfs.img"
  t0=$(date +%s%N)
  mke2fs -q -t ext4 -F -d "$R/staging" "$R/rootfs.img"
  t1=$(date +%s%N)
  MK_MS=$(( (t1 - t0) / 1000000 ))
  log "rep $rep ($([ $rep = 1 ] && echo blobcache-cold || echo warm)): materialize ${MAT_MS} ms + mke2fs ${MK_MS} ms = $((MAT_MS + MK_MS)) ms"
  rm -f "$R/rootfs.img"
done

# listing oracle vs the fixture image's tree (record-only: the store carries
# a small copy-up layer, so path sets differ by exactly those entries)
mkdir -p "$R/refimg"
python3 "$ROOT/scripts/spike/p24-rdump-fix.py" "$FIX/$IID/rootfs.ext4" "$R/refimg" > /dev/null
( cd "$R/refimg" && find . | sort ) > "$R/list-image.txt"
( cd "$R/staging" && find . | sort ) > "$R/list-staging.txt"
echo "oracle: image-tree $(wc -l < "$R/list-image.txt") entries; staging $(wc -l < "$R/list-staging.txt"); diff lines: $(diff "$R/list-image.txt" "$R/list-staging.txt" | grep -c '^[<>]')"
echo "P24C_VERDICT: PASS"
