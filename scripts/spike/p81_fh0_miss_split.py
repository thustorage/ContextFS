#!/usr/bin/env python3
"""p81 fh0 dir-cache miss split (first-touch vs invalidation-re-touch).

Reads the census detail streams (census-fs-*.jsonl) from p74-style detail
cells and analyzes the "om" (opendir_miss) events added in p81:
  - total misses, unique dir inodes
  - first-miss-per-inode (≈ first touch; the cache is unbounded and never
    evicts, so a 2nd+ miss on the same inode is an invalidation-re-touch
    after a child-set mutation)
  - the repeat-miss tail (which inodes churn)

Prices the patch-vs-drop lever (bump_and_patch on the dir cache slot):
its ceiling is the invalidation-re-touch class; first-touch is irreducible
without warming (a bad trade — moves ~1 ms into the lookup path).

Usage: p81_fh0_miss_split.py <cell-dir>...
"""
import glob
import json
import os
import sys
from collections import Counter


def om_events(cell):
    for f in sorted(glob.glob(os.path.join(cell, "*", "run", "census-fs-*.jsonl"))):
        with open(f) as fh:
            for line in fh:
                line = line.strip()
                if not line:
                    continue
                try:
                    ev = json.loads(line)
                except json.JSONDecodeError:
                    continue
                if ev.get("type") == "om":
                    yield ev


def main():
    cells = sys.argv[1:]
    if not cells:
        print(__doc__)
        return 2
    for cell in cells:
        events = list(om_events(cell))
        if not events:
            print(f"{cell}: no om events (instrument not armed? needs AGENTVFS_CENSUS_DETAIL=1 build w/ p81)")
            continue
        counts = Counter(ev["ino"] for ev in events)
        first = len(counts)                      # one first-miss per inode
        repeat = len(events) - first             # 2nd+ misses = invalidation-re-touch
        top = counts.most_common(8)
        span_ms = events[-1]["mono_ms"] - events[0]["mono_ms"] if len(events) > 1 else 0
        print(f"{cell}:")
        print(f"  om events: {len(events)} over {span_ms} ms")
        print(f"  unique dir inodes (first-touch misses): {first} ({100.0*first/len(events):.1f}%)")
        print(f"  invalidation-re-touch misses:           {repeat} ({100.0*repeat/len(events):.1f}%)")
        print(f"  top churn inodes: {[(ino, n) for ino, n in top]}")
        churn_once = sum(1 for n in counts.values() if n == 1)
        print(f"  inodes missed exactly once: {churn_once}; >5 misses: {sum(1 for n in counts.values() if n > 5)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
