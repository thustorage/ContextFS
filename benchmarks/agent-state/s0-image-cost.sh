#!/usr/bin/env bash
# Phase 19-S0 spike: per-checkpoint tree→ext4 image build cost (spec:
# docs/superpowers/specs/2026-08-15-agentvfs-phase19-block-hybrid-arm-design.md).
#
# Kill bar: full build > 10 s. Measured as materialize-proxy (cp -a into a
# staging dir — same read volume as the future CAS walk) + mke2fs -d (the
# build half, exactly the build-workbench-fixture.sh:883 pattern) on the
# REAL fsdig8 injected rootfs (2.6 GB / 52.8k files / 15.8k dirs+links).
# Host page-cache state is uncontrolled; rep 1 is treated as cold-ish,
# reps 2-3 warm. Usage: bash benchmarks/agent-state/s0-image-cost.sh
set -euo pipefail

R=/mnt/disk/agentstate/fc-fixture/fsdig8__pytest-5631/rootfs
# /tmp is a 98 G root LV at 97% full — the 2.6 G staging + 4 G image must
# live on /mnt/disk (1.4 T free), which is also the disk the daemon's
# store rides, so the measurement matches the async-build placement.
W=$(mktemp -d /mnt/disk/s0-image-cost.XXXXXX)
trap 'rm -rf "$W"' EXIT

echo "== tree: $(du -sh "$R" | cut -f1), $(find "$R" -type f | wc -l) files"

echo "== xattr spot-check (200-file sample)"
# python drains the whole stream (a head-limit upstream would SIGPIPE find,
# and pipefail+set -e would kill the script — the v1/v2 failure).
find "$R" -type f | python3 -c "
import os, sys
paths = [line.rstrip('\n') for line in sys.stdin]
n = sum(1 for p in paths[:200] if os.listxattr(p, follow_symlinks=False))
print(f'files-with-xattrs: {n}/200 (of {len(paths)})')"

for i in 1 2 3; do
  echo "== rep $i: cp -a (materialize proxy)"
  /usr/bin/time -f "cp_a_s=%e rss_kb=%M" cp -a "$R" "$W/staging" 2>&1 | tail -1
  echo "== rep $i: mke2fs -d (build half)"
  truncate -s 4G "$W/rootfs.img"
  /usr/bin/time -f "mke2fs_s=%e rss_kb=%M" mke2fs -q -t ext4 -F -d "$W/staging" "$W/rootfs.img" 2>&1 | tail -1
  echo "== rep $i: image geometry"
  dumpe2fs -h "$W/rootfs.img" 2>/dev/null | grep -E "Block count|Free blocks|Block size|Inode count" | tr '\n' ' '; echo
  rm -rf "$W/staging" "$W/rootfs.img"
done
echo "== S0 done"
