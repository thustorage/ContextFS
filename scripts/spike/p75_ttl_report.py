#!/usr/bin/env python3
"""p75 TTL-lever sizing report: the repetition structure of the
revalidation class (lookup misses, lookup hits, getattr) beyond the
current 1.0 s timeouts.

Usage: p75_ttl_report.py <cell-dir>...

Per census-fs-*.jsonl file (per-process mono clocks are NEVER merged —
file order is time order within one process only), collects the p75 lk/ga
lines, then simulates cached-entry absorption at candidate TTLs:

  served world model: an arrival means the daemon replied and the kernel
  cached the entry until arrival_time + TTL; a repeat within that window
  is absorbed (never sent); the window is anchored at the last SERVED
  arrival — a hit does not extend a dentry's timeout.

Sanity anchor: at the CURRENT TTL (1.0 s) simulated absorption should be
~0; anything above zero is kernel-side early eviction (dcache pressure),
which a TTL raise cannot reclaim — reported, not hidden.
"""
import glob
import json
import os
import sys

TTLS_S = [1.0, 2.0, 5.0, 10.0, 30.0, 60.0, float("inf")]


def load_streams(path):
    """One census file -> ({key: [mono_ms,...]}, {ino: [mono_ms,...]}) for
    lk (key = (miss, h)) and ga lines. p75b: ga keys become (is_dir, ino)
    when the line carries the mode."""
    lk, ga = {}, {}
    with open(path) as f:
        for line in f:
            try:
                o = json.loads(line)
            except json.JSONDecodeError:
                continue
            t = o.get("type")
            if t == "lk":
                lk.setdefault((o["miss"], o["h"]), []).append(o["mono_ms"])
            elif t == "ga":
                is_dir = (o.get("mode", 0) & 0o170000) == 0o040000
                ga.setdefault((is_dir, o["ino"]), []).append(o["mono_ms"])
    return lk, ga


def absorb(arrivals, ttl_ms):
    """(served, absorbed) at a TTL; window anchored at the last served."""
    served = absorbed = 0
    last = None
    for t in arrivals:
        if last is None or t - last > ttl_ms:
            served += 1
            last = t
        else:
            absorbed += 1
    return served, absorbed


class Acc:
    """Per-class accumulator across a cell's census files."""

    def __init__(self):
        self.total = 0
        self.unique = 0
        # ttl_ms -> (served, absorbed)
        self.at_ttl = {int(t * 1000) if t != float("inf") else -1: [0, 0] for t in TTLS_S}

    def add(self, arrivals):
        self.total += len(arrivals)
        self.unique += 1
        for t in TTLS_S:
            key = int(t * 1000) if t != float("inf") else -1
            s, a = absorb(arrivals, t * 1000)
            self.at_ttl[key][0] += s
            self.at_ttl[key][1] += a


def cell_report(d):
    files = sorted(glob.glob(os.path.join(d, "**", "census-fs-*.jsonl"), recursive=True))
    if not files:
        print(f"{d}: no census-fs-*.jsonl found")
        return None
    # Total ops from each file's last snap (cumulative per process).
    total_ops = 0
    classes = {"lk_miss": Acc(), "lk_hit": Acc(), "ga": Acc(),
               "ga_dir": Acc(), "ga_file": Acc()}
    for p in files:
        lk, ga = load_streams(p)
        with open(p) as f:
            last_snap = None
            for line in f:
                if '"type":"snap"' in line:
                    try:
                        last_snap = json.loads(line)
                    except json.JSONDecodeError:
                        pass
        if last_snap:
            total_ops += sum(v[0] for v in last_snap.get("fs", {}).values())
        for (miss, _h), arr in lk.items():
            classes["lk_miss" if miss else "lk_hit"].add(arr)
        for (is_dir, _ino), arr in ga.items():
            classes["ga"].add(arr)
            classes["ga_dir" if is_dir else "ga_file"].add(arr)

    print(f"== {d}")
    print(f"   census files: {len(files)}  total ops: {total_ops}")
    for name, label in (("lk_miss", "lookup ENOENT (negative-TTL lever)"),
                        ("lk_hit", "lookup hit   (positive entry-TTL lever)"),
                        ("ga", "getattr      (attr-TTL lever)"),
                        ("ga_dir", "  of which DIR"),
                        ("ga_file", "  of which FILE")):
        a = classes[name]
        if not a.total:
            continue
        print(f"   {label}: {a.total} arrivals, {a.unique} unique "
              f"({a.total / max(a.unique, 1):.1f}x repeat), "
              f"share of ALL ops {a.total / total_ops * 100:.1f}%")
        hdr = "      TTL: " + "".join(f"{'inf' if k < 0 else str(k // 1000) + 's':>9}"
                                      for k in sorted(a.at_ttl, key=lambda x: (x < 0, x)))
        print(hdr)
        row = "   served:  " + "".join(f"{a.at_ttl[k][0]:>9}" for k in sorted(a.at_ttl, key=lambda x: (x < 0, x)))
        print(row)
        row = "   removed: " + "".join(f"{a.at_ttl[k][1]:>9}" for k in sorted(a.at_ttl, key=lambda x: (x < 0, x)))
        print(row + "   (absorbed; % of ALL ops below)")
        row = "   % ops:   " + "".join(f"{a.at_ttl[k][1] / total_ops * 100:>8.1f}%" for k in sorted(a.at_ttl, key=lambda x: (x < 0, x)))
        print(row)
    return True


def main():
    for d in sys.argv[1:]:
        cell_report(d.rstrip("/"))


if __name__ == "__main__":
    main()
