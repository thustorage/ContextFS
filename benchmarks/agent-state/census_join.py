#!/usr/bin/env python3
"""census_join.py — Phase 16 attribution dig: join the census JSONL streams
with the driver's steps-log into the per-step budget table (Dig A output).

Usage: census_join.py <cell-out-dir> [<cell-out-dir> ...]

Each <cell-out-dir> is one harness cell (contains run/steps-log.csv and,
when the cell ran with AGENTVFS_FC_CENSUS=1, run/census-fs-*.jsonl and
run/census-mm-*.jsonl). For every exec step with a marker pair the table
shows: driver-side wall, fs op count + in-daemon serve time, read/write
bytes, top ops, and uffd fault/fill budget.

Mechanics:
- Markers and snaps share a per-process clock within one file; cross-file
  correlation uses wall_ms (epoch ms). Each daemon/serve generation writes
  its own file (rollback respawns); generations are sequential in the
  linear shape, so per-file last-snap lookups and a wall-time merge of the
  mm snaps are exact.
- Counter value at a marker = the last snap at or before it in the same
  file. Boundary error: ops completed in the ≤250 ms between the last snap
  and the marker are attributed to the wrong side — ~1% on 20 s steps,
  fine for step-level attribution (and both boundaries err in the same
  direction for the totals).
- Unarmed cells (no census files) print walls only — that is the OFF arm /
  overhead control role.
"""
import argparse
import csv
import glob
import json
import os
import sys
from collections import defaultdict

SAMPLE_MS = 250  # census.rs SAMPLE_PERIOD — the boundary-error bound


def load_steps(path):
    with open(path, newline="") as f:
        return list(csv.DictReader(f))


def load_stream(path):
    """One census JSONL file -> (snaps, markers), file order = time order."""
    snaps, markers = [], []
    with open(path) as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            try:
                o = json.loads(line)
            except json.JSONDecodeError:
                continue
            if o.get("type") == "snap":
                snaps.append(o)
            elif o.get("type") == "marker":
                markers.append(o)
    return snaps, markers


def snap_at(snaps, wall_ms):
    """Last snap at or before wall_ms (None -> caller treats as zeros)."""
    out = None
    for s in snaps:
        if s["wall_ms"] <= wall_ms:
            out = s
        else:
            break
    return out


def fs_totals(snap):
    """{op: (count, total_ns, bytes)} cumulative at the snap; zeros if None."""
    if snap is None:
        return {}
    return {op: (v[0], v[1], v[3]) for op, v in snap.get("fs", {}).items()}


def stage_totals(snap):
    """Phase 17: {stage: (count, total_ns, bytes)} from the snap's stages."""
    if snap is None:
        return {}
    return {s: (v[0], v[1], v[3]) for s, v in snap.get("stages", {}).items()}


def mm_totals(snap):
    if snap is None:
        return (0, 0, 0, 0)
    m = snap.get("mm", {})
    return (m.get("faults", 0), m.get("fills", 0), m.get("bytes", 0),
            m.get("fill_ns", 0))


def mm_totals_at(mm_snaps_by_file, wall_ms):
    """Sum across generation files (sequential, non-overlapping)."""
    faults = fills = nbytes = fill_ns = 0
    for snaps in mm_snaps_by_file:
        f, fl, b, ns = mm_totals(snap_at(snaps, wall_ms))
        faults += f
        fills += fl
        nbytes += b
        fill_ns += ns
    return (faults, fills, nbytes, fill_ns)


def fmt_ops(delta):
    """top ops string from {op: (count, ns, bytes)} delta dicts."""
    by_count = sorted(delta.items(), key=lambda kv: -kv[1][0])[:3]
    by_time = sorted(delta.items(), key=lambda kv: -kv[1][1])[:3]
    cnt = ",".join(f"{k}={v[0]}" for k, v in by_count if v[0] > 0)
    tms = ",".join(f"{k}={v[1] / 1e6:.0f}ms" for k, v in by_time if v[1] > 0)
    return cnt, tms


def join_cell(out_dir):
    run = os.path.join(out_dir, "run")
    steps_path = os.path.join(run, "steps-log.csv")
    if not os.path.exists(steps_path):
        print(f"{out_dir}: no run/steps-log.csv", file=sys.stderr)
        return None
    steps = load_steps(steps_path)

    fs_streams = []  # per generation: (snaps, markers)
    for p in sorted(glob.glob(os.path.join(run, "census-fs-*.jsonl"))):
        fs_streams.append(load_stream(p))
    mm_snaps_by_file = []
    for p in sorted(glob.glob(os.path.join(run, "census-mm-*.jsonl"))):
        s, _ = load_stream(p)
        mm_snaps_by_file.append(s)

    # Marker map: payload -> (wall_ms, fs_totals, stage_totals at that
    # moment in its file)
    begins, ends = {}, {}
    for snaps, markers in fs_streams:
        for m in markers:
            slot = begins if m["payload"].startswith("begin ") else ends
            at = snap_at(snaps, m["wall_ms"])
            slot[m["payload"].split(" ", 1)[1]] = (
                m["wall_ms"], fs_totals(at), stage_totals(at))

    exec_steps = [r for r in steps if r["kind"] == "exec"]
    rows = []
    for r in exec_steps:
        key = f"{r['idx']}:{r['orig']}"
        row = {"idx": r["idx"], "orig": r["orig"], "wall_s": float(r["dur_s"]),
               "rc": r["rc"], "marked": key in begins and key in ends}
        if row["marked"]:
            bw, bfs, bst = begins[key]
            ew, efs, est = ends[key]
            delta = {}
            for op in set(bfs) | set(efs):
                c = efs.get(op, (0, 0, 0))[0] - bfs.get(op, (0, 0, 0))[0]
                ns = efs.get(op, (0, 0, 0))[1] - bfs.get(op, (0, 0, 0))[1]
                b = efs.get(op, (0, 0, 0))[2] - bfs.get(op, (0, 0, 0))[2]
                if c or ns or b:
                    delta[op] = (c, ns, b)
            sdelta = {}
            for s in set(bst) | set(est):
                c = est.get(s, (0, 0, 0))[0] - bst.get(s, (0, 0, 0))[0]
                ns = est.get(s, (0, 0, 0))[1] - bst.get(s, (0, 0, 0))[1]
                b = est.get(s, (0, 0, 0))[2] - bst.get(s, (0, 0, 0))[2]
                if c or ns or b:
                    sdelta[s] = (c, ns, b)
            row["stage_delta"] = sdelta
            row["fs_ops"] = sum(v[0] for v in delta.values())
            row["fs_ns"] = sum(v[1] for v in delta.values())
            row["rd_mb"] = delta.get("read", (0, 0, 0))[2] / 1e6
            row["wr_mb"] = delta.get("write", (0, 0, 0))[2] / 1e6
            row["top_count"], row["top_time"] = fmt_ops(delta)
            bf, bfl, bb, bns = mm_totals_at(mm_snaps_by_file, bw)
            ef, efl, eb, ens = mm_totals_at(mm_snaps_by_file, ew)
            row["mm_faults"] = ef - bf
            row["mm_fills"] = efl - bfl
            row["mm_fill_ns"] = ens - bns
            row["mm_mb"] = (eb - bb) / 1e6
        rows.append(row)
    return steps, rows


def report(out_dir, steps, rows, show_stages=False):
    armed = any(r["marked"] for r in rows)
    print(f"== {out_dir}  ({'armed' if armed else 'walls only'})")
    hdr = (f"{'idx':>4} {'orig':>5} {'wall_s':>8} {'fs_ops':>7} {'fs_ms':>8} "
           f"{'mm_flts':>7} {'mm_fill_ms':>10} {'rd_MB':>7} {'wr_MB':>7}  top-by-count / top-by-time")
    if armed:
        print(hdr)
    tot = defaultdict(float)
    for r in rows:
        tot["wall_s"] += r["wall_s"]
        if not r["marked"]:
            continue
        for k in ("fs_ops", "fs_ns", "mm_faults", "mm_fill_ns", "rd_mb", "wr_mb"):
            tot[k] += r[k]
        print(f"{r['idx']:>4} {r['orig']:>5} {r['wall_s']:>8.2f} {r['fs_ops']:>7} "
              f"{r['fs_ns'] / 1e6:>8.0f} {r['mm_faults']:>7} {r['mm_fill_ns'] / 1e6:>10.0f} "
              f"{r['rd_mb']:>7.1f} {r['wr_mb']:>7.1f}  {r['top_count']} / {r['top_time']}")
        if show_stages and r.get("stage_delta"):
            for s, (c, ns, b) in sorted(r["stage_delta"].items(),
                                        key=lambda kv: -kv[1][1]):
                if ns:
                    print(f"{'':>23}{s:>26} {c:>7} {ns / 1e6:>8.0f}ms "
                          f"{ns / 1e3 / max(c, 1):>8.1f}us")
                elif b:
                    print(f"{'':>23}{s:>26} {c:>7} {'':>9} avg={b / max(c, 1):.1f}")
                else:
                    print(f"{'':>23}{s:>26} {c:>7}")
    verb_wall = sum(float(r["dur_s"]) for r in steps if r["kind"] == "verb")
    print(f"-- exec steps: {len(rows)} ({sum(1 for r in rows if r['marked'])} marked), "
          f"verb wall {verb_wall:.1f}s excluded from step walls")
    print(f"-- totals: wall {tot['wall_s']:.1f}s  fs_ops {int(tot['fs_ops'])}  "
          f"fs_serve {tot['fs_ns'] / 1e9:.2f}s  mm_faults {int(tot['mm_faults'])}  "
          f"mm_fill {tot['mm_fill_ns'] / 1e9:.2f}s")
    if armed and tot["wall_s"] > 0:
        print(f"-- share of exec-step wall: fs_serve {100 * tot['fs_ns'] / 1e9 / tot['wall_s']:.1f}%  "
              f"mm_fill {100 * tot['mm_fill_ns'] / 1e9 / tot['wall_s']:.1f}%  "
              f"(snap boundary error <= {SAMPLE_MS} ms/marker)")
    print()


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("out_dirs", nargs="+")
    ap.add_argument("--stages", action="store_true",
                    help="also print the Phase 17 per-stage breakdown under each marked step")
    args = ap.parse_args()
    for d in args.out_dirs:
        got = join_cell(d)
        if got is not None:
            report(d, *got, show_stages=args.stages)


if __name__ == "__main__":
    main()
