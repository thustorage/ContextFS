#!/usr/bin/env bash
# p69 — meta.log compaction A/B (record: §4ba of benchmarks/agent-state/baselines-config.md)
#
# usage: p69-compact-meta-ab.sh <store-copy> [vmstate]
#
# Drives one compaction on a COPY of a live store (copy it first — table
# adoption is (dev,ino)-keyed, so a fresh copy must be cache-warmed before
# compact_meta's both-tables-adoptable precondition holds):
#   1. warm:  fs_open_bench --migrate (re-stamps data.idx) + one tiny split
#      (re-stamps mem.idx) — both required only on a copied store;
#   2. BEFORE: sizes + read-only open timings (FS) / split open timing (mem);
#   3. RUN:    memsnap compact-meta (default 64 MiB threshold);
#   4. AFTER:  sizes, opens, reads (store_dump tree walk + memsnap export),
#      and the re-compact NOOP fixpoint check.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
RLS="$ROOT/target/release"
STORE="${1:?usage: p69-compact-meta-ab.sh <store-copy> [vmstate]}"
VMSTATE="${2:-/mnt/disk/asfc/1755356/snap-baseline.vmstate}"
WARM_MEM="$(mktemp /tmp/p69-warm.XXXXXX.mem)"
dd if=/dev/zero of="$WARM_MEM" bs=1M count=4 status=none

sizes() { ls -la "$STORE" | grep -E 'meta.log|mem.idx|data.idx|index.snap'; du -sb "$STORE"; }
opens() {
  AGENTVFS_FS_OPEN_TIMING=1 "$RLS/examples/fs_open_bench" "$STORE" --reps 3 2>&1 | grep open
  AGENTVFS_MEM_OPEN_TIMING=1 "$RLS/memsnap" split --firecracker \
    --mem-file "$WARM_MEM" --vmstate "$VMSTATE" --store "$STORE" --fs-root none 2>&1 \
    | grep -E 'memstore open' || true
}

echo "== warm (copy only: re-stamps both tables to the copy's identities) =="
"$RLS/examples/fs_open_bench" "$STORE" --migrate
"$RLS/memsnap" split --firecracker --mem-file "$WARM_MEM" --vmstate "$VMSTATE" \
  --store "$STORE" --fs-root none
echo "== BEFORE =="; sizes; opens
echo "== RUN =="
time "$RLS/memsnap" compact-meta --store "$STORE"
echo "== AFTER =="; sizes; opens
echo "== reads =="
"$RLS/store_dump" "$STORE" --branch "$(strings "$STORE/index.snap" | grep -oE 'cum-[0-9]+-[0-9]+' | head -1)" --list | head -2
"$RLS/memsnap" compact-meta --store "$STORE"   # expect NOTHING TO DO (fixpoint)
rm -f "$WARM_MEM"
