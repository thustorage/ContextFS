#!/usr/bin/env python3
"""tb_report — aggregate the terminal-bench / toolathlon agent-state matrix.

Reads benchmarks/agent-state/out/<task>.<arm>.<shape>/perop.csv +
summary.json and prints per-arm/shape/verb latency stats (the perop.csv
convention from the SWE-bench/OSWorld matrices), plus a cell-green tally.
Writes out/tb-matrix-summary.json.

Usage: python3 tb_report.py [--out-dir benchmarks/agent-state/out]
"""
import argparse
import csv
import json
import statistics
from collections import defaultdict
from pathlib import Path


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--out-dir", default=str(Path(__file__).parent / "out"))
    args = ap.parse_args()
    out_dir = Path(args.out_dir)

    cells = {}  # (task, arm, shape) -> summary
    rows = defaultdict(list)  # (arm, shape, verb) -> [latency_us]
    stores = defaultdict(list)  # (arm, shape, verb) -> [store_bytes_delta]
    for d in sorted(out_dir.glob("*.tb-*.*")) + sorted(out_dir.glob("*.ta-*.*")):
        if not d.is_dir():
            continue
        summ = d / "summary.json"
        perop = d / "perop.csv"
        if not summ.exists() or not perop.exists():
            continue
        s = json.loads(summ.read_text())
        ok = (s["rc_validation"]["unexpected"] == 0 and s["completeness"]["ok"]
              and "error" not in s)
        cells[(s["instance"], s["adapter"], s["shape"])] = ok
        if not ok:
            continue
        for r in csv.DictReader(perop.open()):
            if r["status"] != "ok":
                continue
            k = (s["adapter"], s["shape"], r["verb"])
            rows[k].append(int(r["latency_us"]))
            stores[k].append(int(r["store_bytes_delta"]))

    arms = sorted({c[1] for c in cells})
    shapes = ("linear", "fanout", "reset")
    print("== cell tally ==")
    for arm in arms:
        for shape in shapes:
            tot = sum(1 for (t, a, sh) in cells if a == arm and sh == shape)
            ok = sum(1 for (t, a, sh), v in cells.items()
                     if a == arm and sh == shape and v)
            if tot:
                print(f"{arm:18s} {shape:7s} {ok}/{tot} green")
    print("\n== verb latency (median ms over ok rows; n = verbs serviced) ==")
    print(f"{'arm':18s} {'shape':7s} {'verb':10s} {'n':>4s} {'med_ms':>9s} "
          f"{'p90_ms':>9s} {'store_MB':>9s}")
    table = {}
    for (arm, shape, verb), lats in sorted(rows.items()):
        lats.sort()
        n = len(lats)
        med = statistics.median(lats)
        p90 = lats[min(n - 1, int(0.9 * n))]
        store_mb = sum(stores[(arm, shape, verb)]) / 1e6
        print(f"{arm:18s} {shape:7s} {verb:10s} {n:4d} {med/1000:9.1f} "
              f"{p90/1000:9.1f} {store_mb:9.1f}")
        table[f"{arm}|{shape}|{verb}"] = {
            "n": n, "median_us": med, "p90_us": p90,
            "total_store_bytes": sum(stores[(arm, shape, verb)])}

    green = {f"{t}|{a}|{s}" for k, v in cells.items()
             for t, a, s in [k] if v}
    summary = {"cells_green": sorted(green),
               "cells_bad": sorted(f"{t}|{a}|{s}" for k, v in cells.items()
                                   for t, a, s in [k] if not v),
               "verb_stats": table}
    (out_dir / "tb-matrix-summary.json").write_text(json.dumps(summary, indent=1))
    print(f"\nsummary -> {out_dir/'tb-matrix-summary.json'}")


if __name__ == "__main__":
    main()
