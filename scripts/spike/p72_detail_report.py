#!/usr/bin/env python3
"""p72 census-detail report: size the fs-arm op-count levers from a
detail-armed dig cell.

Usage: p72_detail_report.py <cell-dir>...

Per cell: globs census-fs-*.jsonl (one per daemon lifetime; counters are
per-process cumulative, so cell totals = SUM of each file's last snap),
cuts chain records into exec-step windows by marker mono_ms, and prints:

  A1 scope   flush.ro / flush total            (NOFLUSH removable share)
  A2 scope   opendir+releasedir count, opendir serve ns
  B1 walk    sum((d-1)*hist[d]) / positive lookups
  B1 comp.   RO, write-free chains by rbytes threshold + estimated ops
             collapsed per chain (open+reads+flush+release -> 1)
"""
import glob
import json
import os
import sys

COMPOUND_THRESHOLDS = [128 * 1024, 256 * 1024, 512 * 1024, 1024 * 1024, 4 * 1024 * 1024]


def parse_file(path):
    snaps, markers, chains = [], [], []
    with open(path) as f:
        for line in f:
            try:
                o = json.loads(line)
            except json.JSONDecodeError:
                continue
            t = o.get("type")
            if t == "snap":
                snaps.append(o)
            elif t == "marker":
                markers.append(o)
            elif t == "chain":
                chains.append(o)
    return snaps, markers, chains


def windows(markers):
    """Pair 'begin N'/'end N' marker payloads into (begin_ms, end_ms)."""
    begins = {}
    out = []
    for m in markers:
        parts = m.get("payload", "").split()
        if len(parts) != 2:
            continue
        if parts[0] == "begin":
            begins[parts[1]] = m["mono_ms"]
        elif parts[0] == "end" and parts[1] in begins:
            out.append((begins.pop(parts[1]), m["mono_ms"]))
    return sorted(out)


def cell_report(d):
    files = sorted(glob.glob(os.path.join(d, "**", "census-fs-*.jsonl"), recursive=True))
    if not files:
        print(f"{d}: no census-fs-*.jsonl found")
        return None
    all_snaps, all_markers, all_chains = [], [], []
    fs_totals, stage_totals, lu_depth = {}, {}, [0] * 12
    for p in files:
        snaps, markers, chains = parse_file(p)
        all_markers += markers
        all_chains += chains
        if snaps:
            last = snaps[-1]  # cumulative per process
            for op, v in last.get("fs", {}).items():
                fs_totals[op] = fs_totals.get(op, 0) + v[0]
            for st, v in last.get("stages", {}).items():
                stage_totals[st] = stage_totals.get(st, 0) + v[0]
            det = last.get("detail")
            if det:
                lu_depth = [a + b for a, b in zip(lu_depth, det.get("lu_depth", [0] * 12))]
        all_snaps += snaps  # kept for possible per-window cuts later

    total_ops = sum(fs_totals.values())
    wins = windows(sorted(all_markers, key=lambda m: m["mono_ms"]))
    in_win = [c for c in all_chains if any(b <= c["mono_ms"] <= e for b, e in wins)]

    print(f"== {d}")
    print(f"   census files: {len(files)}  total ops: {total_ops}  "
          f"chains: {len(all_chains)} (in exec windows: {len(in_win)})")

    # --- A1: NOFLUSH scope
    fr, fw = stage_totals.get("flush.ro", 0), stage_totals.get("flush.rw", 0)
    fo = fs_totals.get("flush", 0)
    print(f"   A1 NOFLUSH: flush.ro={fr} flush.rw={fw} (flush op total {fo})"
          f"  removable share of ALL ops: {fr / total_ops * 100:.1f}%" if total_ops else "")

    # --- A2: opendir share
    od, rd = fs_totals.get("opendir", 0), fs_totals.get("releasedir", 0)
    print(f"   A2 no_opendir: opendir={od} releasedir={rd}"
          f"  pair share of ALL ops: {(od + rd) / total_ops * 100:.1f}%" if total_ops else "")

    # --- B1 walk fusion
    pos_lookups = sum(lu_depth[1:])
    removable = sum((d - 1) * lu_depth[d] for d in range(2, 12))
    unk = lu_depth[0]
    print(f"   B1 walk: positive lookups {pos_lookups} (parent-unknown {unk}), "
          f"depth hist[1..11]: {lu_depth[1:]}")
    if total_ops:
        print(f"          removable walk components {removable} "
              f"= {removable / total_ops * 100:.1f}% of ALL ops")

    # --- B1 compound fusion (chains)
    for label, chains in (("all", all_chains), ("exec-windows", in_win)):
        ro = [c for c in chains if c["ro"]]
        print(f"   B1 chains ({label}): {len(chains)} total, {len(ro)} ro")
        for t in COMPOUND_THRESHOLDS:
            comp = [c for c in ro if c["writes"] == 0 and 0 < c["rbytes"] <= t]
            if not comp:
                continue
            mean_reads = sum(c["reads"] for c in comp) / len(comp)
            saved = sum(1 + c["reads"] + 1 + 1 - 1 for c in comp)  # open+reads+flush+release -> 1
            print(f"      ro+no-write+rbytes<={t // 1024}KiB: {len(comp)} chains "
                  f"(mean reads {mean_reads:.1f}), est. ops collapsed {saved}"
                  f" = {saved / total_ops * 100:.1f}% of ALL ops" if total_ops else "")
    reads_hist = {}
    for c in all_chains:
        b = "0" if c["reads"] == 0 else "1" if c["reads"] == 1 else \
            "2-4" if c["reads"] <= 4 else "5-16" if c["reads"] <= 16 else "17+"
        reads_hist[b] = reads_hist.get(b, 0) + 1
    print(f"   reads-per-chain hist: {dict(sorted(reads_hist.items()))}")
    return True


def main():
    for d in sys.argv[1:]:
        cell_report(d.rstrip("/"))


if __name__ == "__main__":
    main()
