#!/usr/bin/env python3
"""p121 post-notify attribution census: the fs-arm op profile after the
p120 flip (notify channel default-on, vmlinuz-notify2 stack, 30 s armed
TTL + ATTR_UPDATE push + suppression).

Runs on the EXISTING p120 census A/B on-arm cells (detail-armed, the
armed posture = the current defaults). No new VM runs.

Questions, in the house's census-first order:

  A. What class is dominant now? (p74-style per-op + class rollups, plus
     the DAX map/unmap pair the p74 report predates)
  B. The exec/mmap quad: open+setupmapping+removemapping+release around
     DAX-marked execs — count and serve share; window-churn indicator
     (removemapping ≈ setupmapping => reclaim churn, capacity-bound).
  C. compound-CW sizing, the p113 revisit on the storm shapes:
     - open()-path CW: chains ro=0, reads==0, wbytes <= cap (the p113 cut)
     - create()-path CW: create() never arms a chain record, so
       create-path writes = snap write count - sum(chain.writes).
       Collapsible ops ~= creates + create-path-writes + creates
       (release) - 1 per compound; reported as a range [writes-only,
       writes+mean-fill]. Bar: >=3% of step ops (p113's bar).
  D. Residual revalidation structure: lk miss/distinct/repeat shape at
     the armed 30 s TTL (the lever is exhausted; this is the audit), ga
     mode split (dir vs reg) and the MODSIZE join (ga on an ino with a
     write chain, arriving within 5 s of that chain's release).
  E. fh0 dir-cache misses (om): first-touch vs re-touch split (p81's
     floor check on the new posture).

Usage: p121_post_notify_report.py <cell-dir>...
Cell dir = the arm dir containing */run/census-fs-*.jsonl (same layout
the p72/p74 reports take).
"""
import glob
import json
import os
import statistics
import sys

CW_CAPS = [4 * 1024, 64 * 1024, 128 * 1024, 1024 * 1024]
MODSIZE_WINDOW_MS = 5000


def parse_file(path):
    snaps, chains, lks, gas, oms = [], [], [], [], []
    with open(path) as f:
        for line in f:
            try:
                o = json.loads(line)
            except json.JSONDecodeError:
                continue
            t = o.get("type")
            if t == "snap":
                snaps.append(o)
            elif t == "chain":
                chains.append(o)
            elif t == "lk":
                lks.append(o)
            elif t == "ga":
                gas.append(o)
            elif t == "om":
                oms.append(o)
    return snaps, chains, lks, gas, oms


def pctiles(xs, ps=(50, 90, 99)):
    if not xs:
        return {p: 0 for p in ps}
    xs = sorted(xs)
    return {p: xs[min(len(xs) - 1, int(len(xs) * p / 100))] for p in ps}


def cell_report(d):
    files = sorted(glob.glob(os.path.join(d, "**", "census-fs-*.jsonl"), recursive=True))
    if not files:
        print(f"{d}: no census-fs-*.jsonl found")
        return None
    fs_totals, stage_totals = {}, {}
    chains, lks, gas, oms = [], [], [], []
    for p in files:
        snaps, ch, lk, ga, om = parse_file(p)
        chains += ch
        lks += lk
        gas += ga
        oms += om
        if snaps:
            last = snaps[-1]
            for op, v in last.get("fs", {}).items():
                cur = fs_totals.get(op, [0, 0, 0, 0])
                fs_totals[op] = [cur[0] + v[0], cur[1] + v[1],
                                 max(cur[2], v[2]), cur[3] + v[3]]
            for st, v in last.get("stages", {}).items():
                cur = stage_totals.get(st, [0, 0, 0, 0])
                stage_totals[st] = [cur[0] + v[0], cur[1] + v[1],
                                    max(cur[2], v[2]), cur[3] + v[3]]

    total_ops = sum(v[0] for v in fs_totals.values())
    total_ns = sum(v[1] for v in fs_totals.values())
    cnt = lambda op: fs_totals.get(op, [0, 0])[0]
    ns = lambda op: fs_totals.get(op, [0, 0])[1]

    print(f"== {d}")
    print(f"   total ops {total_ops}  serve {total_ns / 1e6:.0f} ms  "
          f"chains {len(chains)}  lk {len(lks)}  ga {len(gas)}  om {len(oms)}")

    # --- A: top ops by count and by serve
    print("   top ops by count:")
    for op, v in sorted(fs_totals.items(), key=lambda kv: -kv[1][0])[:10]:
        print(f"     {op:<14} {v[0]:>7} ({v[0] / total_ops * 100:4.1f}%)  "
              f"serve {v[1] / 1e6:>7.0f} ms ({v[1] / max(total_ns, 1) * 100:4.1f}%)")
    print("   top ops by serve:")
    for op, v in sorted(fs_totals.items(), key=lambda kv: -kv[1][1])[:6]:
        print(f"     {op:<14} serve {v[1] / 1e6:>7.0f} ms ({v[1] / max(total_ns, 1) * 100:4.1f}%)  "
              f"n={v[0]}  {v[1] / 1e3 / max(v[0], 1):.1f} us/op")

    # --- B: DAX map/unmap + exec quad
    sm, rm = cnt("setupmapping"), cnt("removemapping")
    if sm or rm:
        quad = min(sm, rm) * 4
        print(f"   DAX: setupmapping {sm} ({sm / total_ops * 100:.1f}%), "
              f"removemapping {rm} ({rm / total_ops * 100:.1f}%), "
              f"map serve {ns('setupmapping') / 1e6:.0f} + unmap {ns('removemapping') / 1e6:.0f} ms "
              f"= {(ns('setupmapping') + ns('removemapping')) / max(total_ns, 1) * 100:.1f}% of serve")
        print(f"        exec-quad estimate (4 x map pairs): {quad} ops = "
              f"{quad / total_ops * 100:.1f}% of ALL ops; "
              f"churn ratio rm/sm = {rm / max(sm, 1):.2f}")

    # --- C: compound-CW sizing
    wr = [c for c in chains if c["writes"] > 0]
    chain_writes = sum(c["writes"] for c in chains)
    snap_writes = cnt("write")
    creates = cnt("create")
    create_path_writes = max(0, snap_writes - chain_writes)
    print(f"   CW sizing: write chains (open-path) {len(wr)} "
          f"(writes {chain_writes}, wbytes p50/p90/p99 "
          f"{pctiles([c['wbytes'] for c in wr])[50]}/{pctiles([c['wbytes'] for c in wr])[90]}/{pctiles([c['wbytes'] for c in wr])[99]});"
          f" snap writes {snap_writes} -> create-path writes ~{create_path_writes} over {creates} creates")
    for cap in CW_CAPS:
        open_cw = [c for c in wr if c["reads"] == 0 and c["wbytes"] <= cap]
        saved = sum(c["writes"] + 1 for c in open_cw)  # open+writes+release -> 1
        print(f"      open-path CW wbytes<={cap // 1024}KiB: {len(open_cw)} chains, "
              f"collapsible {saved} = {saved / total_ops * 100:.2f}% of ALL ops")
    if creates:
        mean_w = create_path_writes / creates
        lo = creates + create_path_writes  # every create collapses + its writes
        hi = lo + creates                  # plus the release
        print(f"      create-path CW (all creates): collapsible ~[{lo},{hi}] = "
              f"[{lo / total_ops * 100:.2f},{hi / total_ops * 100:.2f}]% of ALL ops "
              f"(mean create-path writes/create {mean_w:.1f}); p113 bar = 3%")
    # p113's own cut for comparability: small-write chains of all opens
    small = [c for c in wr if c["wbytes"] <= 128 * 1024]
    if chains:
        print(f"      p113-comparable: small-write chains {len(small)}/{len(chains)} "
              f"open lifetimes = {len(small) / len(chains) * 100:.1f}% "
              f"(median wbytes {pctiles([c['wbytes'] for c in small])[50]} B)")

    # --- D: residual revalidation
    if lks:
        misses = sum(1 for l in lks if l["miss"])
        by_h = {}
        for l in lks:
            by_h.setdefault(l["h"], []).append((l["mono_ms"], l["miss"]))
        distinct = len(by_h)
        first_touch_miss = sum(1 for v in by_h.values() if v[0][1])
        absorbed_30 = 0
        absorbed_inf = 0
        for v in by_h.values():
            anchor = None
            for t, miss in v:  # arrival order; served arrivals re-anchor
                if anchor is not None:
                    if t - anchor <= 30000:
                        absorbed_30 += 1
                    absorbed_inf += 1
                anchor = t
        print(f"   lk: {len(lks)} exits, miss {misses} ({misses / len(lks) * 100:.1f}%), "
              f"distinct names {distinct}, first-touch-miss {first_touch_miss}; "
              f"repeat exits {len(lks) - distinct}, absorbable@30s {absorbed_30}, "
              f"@inf {absorbed_inf} ({absorbed_inf / total_ops * 100:.1f}% of ALL ops)")
    if gas:
        dir_ga = sum(1 for g in gas if g.get("mode", 0) & 0o170000 == 0o040000)
        reg_ga = len(gas) - dir_ga
        write_inos = {}
        for c in chains:
            if c["writes"] > 0:
                write_inos.setdefault(c["ino"], []).append(
                    (c["mono_ms"] - c["held_ms"], c["mono_ms"]))
        modsize = 0
        for g in gas:
            for t0, t1 in write_inos.get(g["ino"], []):
                if t0 - MODSIZE_WINDOW_MS <= g["mono_ms"] <= t1 + MODSIZE_WINDOW_MS:
                    modsize += 1
                    break
        print(f"   ga: {len(gas)} total, dir {dir_ga} ({dir_ga / len(gas) * 100:.0f}%), "
              f"reg {reg_ga}; MODSIZE-ish (ino with write chain, +-5 s) {modsize} "
              f"({modsize / total_ops * 100:.2f}% of ALL ops)")

    # --- E: fh0 dir misses
    if oms:
        by_ino = {}
        for o in oms:
            by_ino[o["ino"]] = by_ino.get(o["ino"], 0) + 1
        retouch = sum(v - 1 for v in by_ino.values())
        print(f"   om: {len(oms)} misses over {len(by_ino)} dirs "
              f"(re-touch {retouch}, {retouch / len(oms) * 100:.1f}%)")
    return True


def main():
    for d in sys.argv[1:]:
        cell_report(d.rstrip("/"))


if __name__ == "__main__":
    main()
