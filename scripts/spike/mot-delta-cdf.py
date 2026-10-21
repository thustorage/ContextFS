#!/usr/bin/env python3
"""Motivation figure E1: per-checkpoint changed bytes and store growth.

Reads verbs-detail.jsonl from agent-state harness cells (no new runs needed
for the four existing families) and plots, per workload family, the CDF of
  left:  memory bytes changed between two checkpoints (dirty_pages x 4096,
         the union KVM + vhost-user dirty log the adapter recorded), and
  right: the store bytes the checkpoint appended (store_bytes_delta —
         post-dedup new content, files + memory + metadata).

Sources default to the recorded gate outputs under /mnt/disk/tmp; fresh
cells (e.g. the AutomationBench/OSWorld cells run for the recurrence figure)
can be added with --extra "Family=<glob>".

usage: mot-delta-cdf.py [--out <pdf>] [--extra "Family=<dir-glob>"]...
"""
import argparse
import glob
import json
import os
import sys

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt

SOURCES = [
    ("SWE-bench", "/mnt/disk/tmp/p14-gate-p126-lazy/run*/", ".agentvfs-fc."),
    ("terminal-bench", "/mnt/disk/tmp/gate26-tb/", ".tb-agentvfs-fc."),
    ("Toolathlon", "/mnt/disk/tmp/gate27-toolathlon/", ".ta-agentvfs-fc."),
    ("CyberGym", "/mnt/disk/tmp/gate28-cybergym/", ".cg-agentvfs-fc."),
]

MIB = 1024.0 * 1024.0
PAGE = 4096


def collect(dir_glob, arm_marker):
    """-> (rows, n_cells): rows are (dirty_bytes, store_bytes, present_pages)
    per checkpoint."""
    rows = []
    cells = 0
    for cell in sorted(glob.glob(os.path.join(dir_glob, f"*{arm_marker}*"))):
        vd = os.path.join(cell, "verbs-detail.jsonl")
        if not os.path.isfile(vd):
            continue
        cells += 1
        for line in open(vd):
            if '"checkpoint"' not in line:
                continue
            try:
                m = json.loads(line)
            except json.JSONDecodeError:
                continue
            if m.get("verb") != "checkpoint" or m.get("status", "ok") != "ok":
                continue
            if m.get("dirty_pages") is None or m.get("store_bytes_delta") is None:
                continue
            rows.append(
                (
                    m["dirty_pages"] * PAGE,
                    m["store_bytes_delta"],
                    m.get("present_pages") or 0,
                )
            )
    return rows, cells


def cdf(xs):
    xs = sorted(xs)
    n = len(xs)
    return xs, [(i + 1) / n for i in range(n)]


def pct(xs, q):
    if not xs:
        return float("nan")
    xs = sorted(xs)
    return xs[min(len(xs) - 1, int(q * len(xs)))]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", default="docs/papers/agentvfs-latex/figs/delta-cdf.pdf")
    ap.add_argument("--extra", action="append", default=[],
                    help='"Family=<dir-glob>" — cell dirs must match the agentvfs arm')
    ap.add_argument("--arm-marker", default=".agentvfs-fc.",
                    help="substring selecting the agentvfs arm in --extra globs")
    args = ap.parse_args()

    sources = list(SOURCES)
    for spec in args.extra:
        fam, _, gl = spec.partition("=")
        sources.append((fam, gl, args.arm_marker))

    data = {}
    for fam, gl, marker in sources:
        rows, cells = collect(gl, marker)
        if rows:
            data[fam] = (rows, cells)

    if not data:
        sys.exit("no checkpoint rows found under any source")

    print(f"{'family':<16} {'cells':>5} {'ckpts':>5} "
          f"{'dirty p50':>9} {'dirty p90':>9} {'dirty max':>9} {'dirty%':>6} "
          f"{'store p50':>9} {'store p90':>9}")
    for fam, (rows, cells) in data.items():
        dirty = [r[0] / MIB for r in rows]
        store = [r[1] / MIB for r in rows]
        frac = [r[0] / (r[2] * PAGE) for r in rows if r[2]]
        print(f"{fam:<16} {cells:>5} {len(rows):>5} "
              f"{pct(dirty, .5):>9.1f} {pct(dirty, .9):>9.1f} {max(dirty):>9.1f} "
              f"{(100 * pct(frac, .5)) if frac else float('nan'):>5.1f}% "
              f"{pct(store, .5):>9.1f} {pct(store, .9):>9.1f}")

    fig, (axl, axr) = plt.subplots(1, 2, figsize=(7.0, 2.6))
    for fam, (rows, cells) in data.items():
        xs, ys = cdf([r[0] / MIB for r in rows])
        axl.plot(xs, ys, label=f"{fam} ({cells} cells)", lw=1.4)
        xs, ys = cdf([r[1] / MIB for r in rows])
        axr.plot(xs, ys, label=fam, lw=1.4)
    axl.set_xscale("log")
    axr.set_xscale("log")
    axl.set_xlabel("memory dirtied per checkpoint interval (MiB)")
    axr.set_xlabel("store growth per checkpoint (MiB)")
    axl.set_ylabel("CDF")
    axr.set_ylabel("CDF")
    axl.set_title("changed state per interval")
    axr.set_title("new content stored per checkpoint")
    for ax in (axl, axr):
        ax.grid(True, which="both", alpha=0.3)
        ax.set_ylim(0, 1.0)
    axl.legend(fontsize=7, loc="lower right")
    fig.tight_layout()
    os.makedirs(os.path.dirname(args.out), exist_ok=True)
    fig.savefig(args.out)
    print(f"wrote {args.out}")


if __name__ == "__main__":
    main()
