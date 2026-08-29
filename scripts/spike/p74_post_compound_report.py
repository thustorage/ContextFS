#!/usr/bin/env python3
"""p74 post-compound census report: the fs-arm op profile after the p73
flip (compound-RO default-on + the vmlinuz-compound fs-arm default).

Usage: p74_post_compound_report.py <cell-dir>...

Same parsing mechanics as p72_detail_report.py (cell totals = SUM of each
census-fs-*.jsonl last snap; chain records cut into exec-step windows by
marker mono_ms). Re-asks the p72 sizing cuts on the new, smaller base and
adds what the p74 question needs — "what class is dominant now":

  - the full per-op table (count, share of ALL ops, serve ms, us/op)
  - class rollups (revalidation / data / lifecycle / dir / forget / rest)
  - compound_ro engagement + decline-gauge cross-check
  - A1 flush.ro scope, B1 walk depth, B1 residual compound scope (the
    classes the daemon still declines: empty/scratch/deleted/oversize),
    reads-per-chain histogram — all directly comparable to the p72 report
"""
import glob
import json
import os
import sys

COMPOUND_THRESHOLDS = [128 * 1024, 256 * 1024, 512 * 1024, 1024 * 1024, 4 * 1024 * 1024]

# Post-compound class buckets (op names = census.rs OP_NAMES).
CLASSES = {
    "revalidation": ["lookup", "getattr"],
    "data": ["read", "write", "compound_ro"],
    "lifecycle": ["open", "create", "flush", "release", "fsync"],
    "dir": ["opendir", "readdir", "readdirplus", "releasedir", "fsyncdir"],
    "forget": ["forget", "batch_forget"],
    "xattr": ["setxattr", "getxattr", "listxattr", "removexattr"],
    "mutation": ["mkdir", "mknod", "unlink", "rmdir", "rename", "link",
                 "symlink", "setattr"],
}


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
    all_markers, all_chains = [], []
    fs_totals, stage_totals, lu_depth = {}, {}, [0] * 12
    for p in files:
        snaps, markers, chains = parse_file(p)
        all_markers += markers
        all_chains += chains
        if snaps:
            last = snaps[-1]  # cumulative per process
            for op, v in last.get("fs", {}).items():
                # [count, total_ns, max_ns, bytes]
                cur = fs_totals.get(op, [0, 0, 0, 0])
                fs_totals[op] = [cur[0] + v[0], cur[1] + v[1],
                                 max(cur[2], v[2]), cur[3] + v[3]]
            for st, v in last.get("stages", {}).items():
                cur = stage_totals.get(st, [0, 0, 0, 0])
                stage_totals[st] = [cur[0] + v[0], cur[1] + v[1],
                                    max(cur[2], v[2]), cur[3] + v[3]]
            det = last.get("detail")
            if det:
                lu_depth = [a + b for a, b in zip(lu_depth, det.get("lu_depth", [0] * 12))]

    total_ops = sum(v[0] for v in fs_totals.values())
    total_ns = sum(v[1] for v in fs_totals.values())
    wins = windows(sorted(all_markers, key=lambda m: m["mono_ms"]))
    in_win = [c for c in all_chains if any(b <= c["mono_ms"] <= e for b, e in wins)]

    print(f"== {d}")
    print(f"   census files: {len(files)}  total ops: {total_ops}  "
          f"serve total: {total_ns / 1e6:.0f} ms  "
          f"chains: {len(all_chains)} (in exec windows: {len(in_win)})")

    # --- full per-op table
    print("   per-op (by count):")
    print(f"     {'op':<14} {'count':>7} {'share':>6} {'serve_ms':>9} {'us/op':>7}")
    for op, v in sorted(fs_totals.items(), key=lambda kv: -kv[1][0]):
        c, ns = v[0], v[1]
        print(f"     {op:<14} {c:>7} {c / total_ops * 100:>5.1f}% "
              f"{ns / 1e6:>9.0f} {ns / 1e3 / max(c, 1):>7.1f}")

    # --- class rollups
    print("   classes (share of ALL ops / share of serve):")
    for name, ops in CLASSES.items():
        c = sum(fs_totals.get(o, [0])[0] for o in ops)
        ns = sum(fs_totals.get(o, [0, 0])[1] for o in ops)
        if c:
            print(f"     {name:<13} {c:>7} {c / total_ops * 100:>5.1f}%  "
                  f"serve {ns / 1e6:>7.0f} ms ({ns / max(total_ns, 1) * 100:.1f}%)")

    # --- compound engagement cross-check
    comp = fs_totals.get("compound_ro", [0, 0])[0]
    decl = stage_totals.get("compound_ro.decline", [0])[0]
    print(f"   compound: served {comp}, declines {decl} "
          f"(share of ALL ops {comp / total_ops * 100:.1f}%)" if total_ops else "")

    # --- A1: NOFLUSH scope on the new base
    fr = stage_totals.get("flush.ro", [0])[0]
    fw = stage_totals.get("flush.rw", [0])[0]
    fo = fs_totals.get("flush", [0])[0]
    if total_ops:
        print(f"   A1 NOFLUSH: flush.ro={fr} flush.rw={fw} (flush op total {fo})"
              f"  removable share of ALL ops: {fr / total_ops * 100:.1f}%")

    # --- A2: opendir (post-flip should be 0)
    od = fs_totals.get("opendir", [0])[0]
    rd = fs_totals.get("releasedir", [0])[0]
    print(f"   A2 no_opendir: opendir={od} releasedir={rd}")

    # --- B1 walk fusion on the new base
    pos_lookups = sum(lu_depth[1:])
    removable = sum((dd - 1) * lu_depth[dd] for dd in range(2, 12))
    unk = lu_depth[0]
    print(f"   B1 walk: positive lookups {pos_lookups} (parent-unknown {unk}), "
          f"depth hist[1..11]: {lu_depth[1:]}")
    if total_ops:
        print(f"          removable walk components {removable} "
              f"= {removable / total_ops * 100:.1f}% of ALL ops "
              f"(lookup op count {fs_totals.get('lookup', [0])[0]})")

    # --- B1 residual compound scope (what still opens the stock way)
    for label, chains in (("all", all_chains), ("exec-windows", in_win)):
        ro = [c for c in chains if c["ro"]]
        print(f"   B1 residual chains ({label}): {len(chains)} total, {len(ro)} ro")
        for t in COMPOUND_THRESHOLDS:
            comp_t = [c for c in ro if c["writes"] == 0 and 0 < c["rbytes"] <= t]
            if not comp_t:
                continue
            mean_reads = sum(c["reads"] for c in comp_t) / len(comp_t)
            saved = sum(1 + c["reads"] + 1 + 1 - 1 for c in comp_t)
            if total_ops:
                print(f"      ro+no-write+rbytes<={t // 1024}KiB: {len(comp_t)} chains "
                      f"(mean reads {mean_reads:.1f}), est. ops collapsible {saved}"
                      f" = {saved / total_ops * 100:.1f}% of ALL ops")
        empty_ro = [c for c in ro if c["writes"] == 0 and c["rbytes"] == 0]
        if empty_ro:
            print(f"      ro+no-write+EMPTY (rbytes=0, declined class): "
                  f"{len(empty_ro)} chains")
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
