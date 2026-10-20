#!/usr/bin/env python3
"""p127 prime-sizing report — the post-rollback revalidation storm census.

Reads one cell's census detail stream (census-fs-*.jsonl with the detail
rows armed) and measures, per rollback (the daemon's "rb-end" markers):

  storm      lk+ga detail rows in [T, T+10s] (the post-GO window)
  share      storm / ALL fs ops in the window (snap-delta counts)
  absorbable storm rows whose target ino was seen BEFORE the rollback
             (the re-touch class — a prime record re-stamps its dentry)
  est_win    absorbable x the cell's own in-window lookup/getattr serve
             cost (ns/op from the snap deltas), in ms. NOTE: this is the
             daemon-side serve cost only — the guest-visible round trip
             (transport + guest kernel) is larger, so the priced win is
             a CONSERVATIVE lower bound.

Fund bars (p127 spec section 2): share >= 5% AND absorption >= 30% AND
est_win >= 200 ms per rollback (median across the cell's rollbacks).

Usage: p127_prime_report.py <cell-dir>   (the dir holding */run/)
"""
import glob
import json
import pathlib
import statistics
import sys

WINDOW_MS = 10_000
BAR_SHARE = 0.05
BAR_ABSORB = 0.30
BAR_WIN_MS = 200.0


def main() -> int:
    cell = pathlib.Path(sys.argv[1])
    files = glob.glob(str(cell / "**" / "census-fs-*.jsonl"), recursive=True)
    if not files:
        print(f"P127_PRIME_SIZING: FAIL — no census stream under {cell}")
        return 1

    markers = []  # mono_ms of each rb-end
    lk = []  # (mono_ms, ino)
    ga = []
    snaps = []  # (mono_ms, {op: [count, ns, ...]})
    for f in files:
        for line in open(f):
            try:
                o = json.loads(line)
            except json.JSONDecodeError:
                continue
            t = o.get("type")
            if t == "marker" and o.get("payload") == "rb-end":
                markers.append(o["mono_ms"])
            elif t == "lk":
                # detail lk rows: (h = name hash, miss = ENOENT probe) —
                # hash equality is the identity proxy; ENOENT probes are
                # storm but never primable (no positive dentry to re-stamp).
                lk.append((o["mono_ms"], o.get("h"), o.get("miss", False)))
            elif t == "ga":
                ga.append((o["mono_ms"], o.get("ino"), False))
            elif t == "snap":
                snaps.append((o["mono_ms"], o.get("fs", {})))
    if not markers:
        print("P127_PRIME_SIZING: FAIL — no rb-end markers (the daemon "
              "binary predates the p127 marker?)")
        return 1
    snaps.sort(key=lambda s: s[0])

    def snap_delta(t0, t1):
        """Cumulative-count delta across the [t0, t1] snaps."""
        before = None
        after = None
        for m, fs in snaps:
            if m <= t0:
                before = fs
            if m <= t1:
                after = fs
            else:
                break
        if before is None or after is None:
            return {}, {}
        ops, ns = {}, {}
        for op, v in after.items():
            dv = v[0] - before.get(op, [0])[0]
            dn = v[1] - before.get(op, [0, 0])[1]
            if dv > 0:
                ops[op] = dv
                ns[op] = dn
        return ops, ns

    rows = []
    for t in markers:
        pre_seen = {k for m, k, _miss in lk if m < t} | {k for m, k, _m in ga if m < t}
        wlk = [(k, miss) for m, k, miss in lk if t <= m < t + WINDOW_MS]
        wga = [k for m, k, _m in ga if t <= m < t + WINDOW_MS]
        storm = len(wlk) + len(wga)
        absorb = sum(1 for k in wga if k in pre_seen) + sum(
            1 for k, miss in wlk if not miss and k in pre_seen)
        ops, ns = snap_delta(t, t + WINDOW_MS)
        total_ops = sum(ops.values())
        lk_serve = ns.get("lookup", 0)
        ga_serve = ns.get("getattr", 0)
        lk_n = ops.get("lookup", 0) + ops.get("getattr", 0)
        per_op_us = (lk_serve + ga_serve) / max(lk_n, 1) / 1000
        est_win_ms = absorb * per_op_us / 1000
        share = storm / max(total_ops, 1)
        absorb_ratio = absorb / max(storm, 1)
        rows.append((t, storm, share, absorb, absorb_ratio, est_win_ms,
                     total_ops, per_op_us))

    print(f"  {'rb-end':>9} {'storm':>6} {'share':>6} {'absorb':>7} {'abs%':>5} "
          f"{'win_ms':>7} {'win_ops':>8} {'us/op':>6}")
    for t, storm, share, absorb, ar, win, tops, c in rows:
        print(f"  {t:>9} {storm:>6} {share:>5.1%} {absorb:>7} {ar:>5.1%} "
              f"{win:>7.1f} {tops:>8} {c:>6.1f}")

    if not rows:
        print("P127_PRIME_SIZING: FAIL — empty windows")
        return 1
    med_share = statistics.median(r[2] for r in rows)
    med_abs = statistics.median(r[4] for r in rows)
    med_win = statistics.median(r[5] for r in rows)
    verdicts = []
    if med_share < BAR_SHARE:
        verdicts.append(f"storm share {med_share:.1%} < {BAR_SHARE:.0%}")
    if med_abs < BAR_ABSORB:
        verdicts.append(f"absorption {med_abs:.1%} < {BAR_ABSORB:.0%}")
    if med_win < BAR_WIN_MS:
        verdicts.append(f"priced win {med_win:.1f} ms < {BAR_WIN_MS:.0f} ms")
    if verdicts:
        print("P127_PRIME_SIZING: PARK — " + "; ".join(verdicts))
        return 1
    print(f"P127_PRIME_SIZING: FUND — storm {med_share:.1%} of window ops, "
          f"absorption {med_abs:.1%}, priced win {med_win:.1f} ms/rollback")
    return 0


if __name__ == "__main__":
    sys.exit(main())
