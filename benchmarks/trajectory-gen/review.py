#!/usr/bin/env python3
"""Corpus review for trajectory selection (spec R3).

Scans a generation run's artifacts and prints per-trajectory metrics used to
pick the frozen arms subset: substantive work (edits + test runs), coverage
elements (package installs, background processes), and shape (step count,
think time). Task resolution is NOT graded.

Usage:
    python3 benchmarks/trajectory-gen/review.py benchmarks/trajectory-gen/out/<run-id> [--top N]
"""
import argparse
import json
from collections import Counter
from pathlib import Path

TEST_MARKERS = ("pytest", "py.test", "python -m pytest", "runtests", "test_")
INSTALL_MARKERS = ("pip install", "pip3 install", "conda install", "apt-get install",
                   "apt install", "pip install -e", "python setup.py install",
                   "pip install -r")
BACKGROUND_MARKERS = ("nohup", "& disown", "setsid", "subprocess.Popen")


def scan(run_dir):
    rows = []
    for meta_path in sorted(Path(run_dir).glob("*.meta.json")):
        m = json.loads(meta_path.read_text())
        if "steps_stats" not in m:
            continue
        s = m["steps_stats"]
        steps = [
            json.loads(l)
            for l in (Path(run_dir) / m["steps_file"]).read_text().splitlines()
        ]
        execs = [x["command"] for x in steps if x["kind"] == "exec"]
        tests = sum(1 for c in execs if any(k in c for k in TEST_MARKERS))
        installs = sum(1 for c in execs if any(k in c for k in INSTALL_MARKERS))
        bg = sum(1 for c in execs if any(k in c for k in BACKGROUND_MARKERS))
        rows.append(
            {
                "iid": m["instance_id"],
                "repo": m["repo"],
                "status": m["status"],
                "steps": s["n_steps"],
                "exec": s["n_exec"],
                "edit": s["n_edit"],
                "think_s": s["think_seconds_total"],
                "tests": tests,
                "installs": installs,
                "bg": bg,
                "malformed": s.get("n_malformed_dropped", 0),
            }
        )
    return rows


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("run_dir")
    ap.add_argument("--top", type=int, default=0, help="show only top N by steps")
    args = ap.parse_args()

    rows = scan(args.run_dir)
    print(f"{'instance':40} {'st':9} {'steps':>5} {'exec':>4} {'ed':>2} "
          f"{'think':>6} {'test':>4} {'pip':>3} {'bg':>2} {'mal':>3}")
    rows.sort(key=lambda r: -r["steps"])
    show = rows[: args.top] if args.top else rows
    for r in show:
        print(f"{r['iid']:40} {r['status']:9} {r['steps']:>5} {r['exec']:>4} {r['edit']:>2} "
              f"{r['think_s']:>6} {r['tests']:>4} {r['installs']:>3} {r['bg']:>2} {r['malformed']:>3}")

    n = len(rows)
    print(f"\n{n} trajectories | repos: {len(set(r['repo'] for r in rows))}")
    print("with installs:", sum(1 for r in rows if r["installs"] > 0),
          "| with tests:", sum(1 for r in rows if r["tests"] >= 3),
          "| with bg:", sum(1 for r in rows if r["bg"] > 0))
    print("status:", dict(Counter(r["status"] for r in rows)))
    print("repos:", dict(Counter(r["repo"] for r in rows)))


if __name__ == "__main__":
    main()
