#!/usr/bin/env python3
"""Motivation figure E2: content recurrence in checkpoint dirty sets.

For each cell recorded by mot-recurrence-run.sh (cells.map: family, cell
dir, kept sandbox dir), walks the checkpoint chain — prepare-time baseline
plus every checkpoint verb — and classifies, per checkpoint, both halves:

  memory: for each page slot whose chunk hash changed vs the previous
          manifest: zero (the canonical zero chunk) | recurred (the hash
          already appears somewhere in the seen-set) | new.
  files:  for each path whose blob hash changed or that newly appears
          (store_dump --root <fs_root> --list): recurred (the content hash
          already appears in the seen-set) | new, weighted by file size.

Default mode resets the seen-set per cell (within-lineage recurrence).
--cumulative carries it across the cells in map order (cross-sandbox
recurrence: "already stored for another sandbox").

Outputs <cell>/recurrence.json per cell and a stacked-bar figure over
cells. Needs target/release/memsnap (dump-manifest) and
target/release/store_dump.

usage: mot-recurrence.py [--map <cells.map>] [--out <pdf>] [--cumulative]
                         [--fanout] [--repo <repo-root>] [--json <path>]

--fanout mode: instead of checkpoint-chain classification, measures FORK
children — for every fork verb in each cell's verbs-detail.jsonl, classifies
every content object (blob/cblob/chunk/cchunk) appended to each child's
private pack as recurred (its hash is already tree-reachable in the parent's
store at the fork checkpoint) or new. Also reports each child's served_bytes
(the memory it faulted in from the parent's captured records — inherited by
construction) from the fork row.
"""
import argparse
import json
import os
import re
import subprocess
import sys

CONTENT_TAGS = ("blob", "cblob", "chunk", "cchunk")

MIB = 1024.0 * 1024.0
PAGE = 4096


def run(cmd):
    return subprocess.run(cmd, check=True, capture_output=True, text=True).stdout


def dump_manifest(memsnap, store, mhash):
    """-> (zero_hash, [hash per slot])"""
    out = run([memsnap, "dump-manifest", mhash, store])
    zero = None
    slots = []
    for line in out.splitlines():
        if line.startswith("#"):
            for kv in line[1:].split():
                k, _, v = kv.partition("=")
                if k == "zero":
                    zero = v
            continue
        _, _, h = line.partition("\t")
        slots.append(h)
    return zero, slots


def dump_tree(store_dump, store, root):
    """-> {path: (kind, hash, size|None)}"""
    out = run([store_dump, store, "--root", root, "--list"])
    tree = {}
    for line in out.splitlines():
        f = {}
        for kv in line.split():
            k, _, v = kv.partition("=")
            f[k] = v
        path = f.get("path")
        if not path:
            continue
        size = f.get("size")
        tree[path] = (f.get("kind"), f.get("hash"),
                      int(size) if size and size != "-" else None)
    return tree


def list_objects(store_dump, store):
    """store_dump --list-objects -> {hash: (tag, record_len)}"""
    out = run([store_dump, store, "--list-objects"])
    objs = {}
    for line in out.splitlines():
        h, _, rest = line.partition("\t")
        tag, _, ln = rest.partition("\t")
        if h:
            objs[h] = (tag, int(ln))
    return objs


def classify_fanout_cell(store_dump, cell_dir, sandbox):
    """Per fork verb: classify each child's privately appended content
    objects against the parent's tree-reachable content at the fork
    checkpoint."""
    rows = [json.loads(l) for l in
            open(os.path.join(cell_dir, "verbs-detail.jsonl"))]
    cks = [(m["seq"], m["fs_root"]) for m in rows
           if m.get("verb") == "checkpoint" and m.get("status", "ok") == "ok"]
    forks = [m for m in rows if m.get("verb") == "fork"
             and m.get("status", "ok") == "ok"]
    out = []
    for fk in forks:
        prior = [r for r in cks if r[0] < fk["seq"]]
        if not prior:
            continue
        _, parent_root = prior[-1]
        ptree = dump_tree(store_dump, os.path.join(sandbox, "store"),
                          parent_root)
        pset = {h for kind, h, _ in ptree.values()
                if kind == "blob" and h}
        for ch in fk.get("children", []):
            cstore = os.path.join(sandbox, f"{fk['label']}-c{ch['idx']}",
                                  "store")
            if not os.path.isfile(os.path.join(cstore, "data.pack")):
                continue
            objs = list_objects(store_dump, cstore)
            content = {h: ln for h, (tag, ln) in objs.items()
                       if tag in CONTENT_TAGS}
            rec = {h: ln for h, ln in content.items() if h in pset}
            new = {h: ln for h, ln in content.items() if h not in pset}
            out.append({
                "fork": fk["label"], "child": ch["idx"],
                "objects": len(content),
                "recurred": len(rec), "new": len(new),
                "recurred_bytes": sum(rec.values()),
                "new_bytes": sum(new.values()),
                "served_bytes": ch.get("served_bytes"),
                "store_bytes": ch.get("store_bytes"),
            })
    return out


def classify_cell(memsnap, store_dump, cell_dir, sandbox, mem_seen, file_seen):
    store = os.path.join(sandbox, "store")
    if not os.path.isfile(os.path.join(store, "mem.pack")):
        raise SystemExit(f"no kept store at {store}")

    chain = []  # (label, fs_root, manifest)
    pb = os.path.join(cell_dir, "run", "prepare-baseline.json")
    if os.path.isfile(pb):
        d = json.load(open(pb))
        if d.get("manifest") and d.get("fs_root"):
            chain.append(("baseline", d["fs_root"], d["manifest"]))
    for line in open(os.path.join(cell_dir, "verbs-detail.jsonl")):
        if '"checkpoint"' not in line:
            continue
        m = json.loads(line)
        if m.get("verb") == "checkpoint" and m.get("status", "ok") == "ok":
            chain.append((f"ck{m['seq']}", m["fs_root"], m["manifest"]))

    prev_slots = None
    prev_tree = None
    per_ck = []
    for label, fs_root, mhash in chain:
        zero, slots = dump_manifest(memsnap, store, mhash)
        tree = dump_tree(store_dump, store, fs_root)
        rec = {"label": label, "mem_pages": len(slots)}
        if prev_slots is not None:
            m_new = m_rec = m_zero = 0
            for old, new in zip(prev_slots, slots):
                if new == old:
                    continue
                if new == zero:
                    m_zero += 1
                elif new in mem_seen:
                    m_rec += 1
                else:
                    m_new += 1
            f_new_b = f_rec_b = f_new_n = f_rec_n = 0
            for path, (kind, h, size) in tree.items():
                if kind != "blob":
                    continue
                old = prev_tree.get(path)
                if old is not None and old[1] == h:
                    continue
                b = size or 0
                if h in file_seen:
                    f_rec_n += 1
                    f_rec_b += b
                else:
                    f_new_n += 1
                    f_new_b += b
            rec.update({
                "mem_changed": m_new + m_rec + m_zero,
                "mem_new": m_new, "mem_recurred": m_rec, "mem_zero": m_zero,
                "file_changed": f_new_n + f_rec_n,
                "file_new": f_new_n, "file_recurred": f_rec_n,
                "file_new_bytes": f_new_b, "file_recurred_bytes": f_rec_b,
            })
            per_ck.append(rec)
        mem_seen.update(slots)
        file_seen.update(h for k, h, _ in tree.values() if h)
        prev_slots, prev_tree = slots, tree
    return per_ck


def short_name(cell_dir):
    b = os.path.basename(cell_dir)
    b = re.sub(r"\.([a-z]+-)?agentvfs-fc\.(linear|fanout|reset)$", "", b)
    if "__" in b:  # django__django-11532 -> django-11532
        b = b.rsplit("__", 1)[1]
    return b[:22]


def main_fanout(args, store_dump):
    cells = []
    for line in open(args.map):
        fam, cell, sandboxes = line.rstrip("\n").split("\t")
        sandbox = None
        for pid in sandboxes.split(","):
            if pid and os.path.isfile(f"/mnt/disk/asfc/{pid}/store/mem.pack"):
                sandbox = f"/mnt/disk/asfc/{pid}"
                break
        if sandbox is None:
            print(f"WARN: no kept store for {fam} ({cell}); skipped")
            continue
        print(f"[{fam}] {os.path.basename(cell)} store={sandbox}")
        recs = classify_fanout_cell(store_dump, cell, sandbox)
        with open(os.path.join(cell, "recurrence-fanout.json"), "w") as f:
            json.dump(recs, f, indent=1)
        cells.append((f"{fam}:{short_name(cell)}", recs))

    if args.json:
        with open(args.json, "w") as f:
            json.dump({lbl: recs for lbl, recs in cells}, f, indent=1)

    print(f"\n{'child':<34} {'objs':>6} {'recur':>6} {'new':>6} {'recur%':>7} "
          f"{'rec MiB':>8} {'new MiB':>8} {'served MiB':>10}")
    rows = []  # (label, rec) flat
    for lbl, recs in cells:
        for r in recs:
            tag = f"{lbl}:{r['fork']}-c{r['child']}"
            rows.append((tag, r))
            tot = r["objects"] or 1
            print(f"{tag[:34]:<34} {r['objects']:>6} {r['recurred']:>6} "
                  f"{r['new']:>6} {100*r['recurred']/tot:>6.1f}% "
                  f"{r['recurred_bytes']/MIB:>8.2f} {r['new_bytes']/MIB:>8.2f} "
                  f"{(r['served_bytes'] or 0)/MIB:>10.1f}")

    if not rows:
        print("no fork rows found")
        return

    import matplotlib
    matplotlib.use("Agg")
    import matplotlib.pyplot as plt
    import numpy as np

    labels = [t for t, _ in rows]
    x = np.arange(len(rows))
    rec = np.array([r["recurred"] for _, r in rows], dtype=float)
    new = np.array([r["new"] for _, r in rows], dtype=float)
    served = np.array([(r["served_bytes"] or 0) / MIB for _, r in rows])

    fig, (axl, axr) = plt.subplots(1, 2, figsize=(7.0, 2.6))
    axl.bar(x, rec, label="recurred (already in parent's store)",
            color="#4c9f70")
    axl.bar(x, new, bottom=rec, label="new content", color="#c25450")
    axl.set_xticks(x, labels, fontsize=6, rotation=30, ha="right")
    axl.set_ylabel("content objects appended\nby the child")
    axl.set_title("file side: child's private writes")
    axl.legend(fontsize=7)

    axr.bar(x, served, color="#5b7fa6")
    axr.set_xticks(x, labels, fontsize=6, rotation=30, ha="right")
    axr.set_ylabel("MiB faulted in")
    axr.set_title("memory side: pages served from\nparent's captured records")
    fig.suptitle("fork children: what they re-create vs inherit", fontsize=9)
    fig.tight_layout()
    os.makedirs(os.path.dirname(args.out), exist_ok=True)
    fig.savefig(args.out)
    print(f"wrote {args.out}")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--map", default="/mnt/disk/tmp/mot-recurrence/cells.map")
    ap.add_argument("--out", default="docs/papers/agentvfs-latex/figs/recurrence.pdf")
    ap.add_argument("--cumulative", action="store_true",
                    help="carry seen-sets across cells (cross-sandbox recurrence)")
    ap.add_argument("--fanout", action="store_true",
                    help="classify fork children instead of checkpoint chains")
    ap.add_argument("--repo", default=os.path.abspath(
        os.path.join(os.path.dirname(__file__), "..", "..")))
    ap.add_argument("--json", default=None)
    args = ap.parse_args()

    memsnap = os.path.join(args.repo, "target/release/memsnap")
    store_dump = os.path.join(args.repo, "target/release/store_dump")

    if args.fanout:
        return main_fanout(args, store_dump)

    mem_seen, file_seen = set(), set()
    cells = []  # (label, per_ck)
    for line in open(args.map):
        fam, cell, sandboxes = line.rstrip("\n").split("\t")
        sandbox = None
        for pid in sandboxes.split(","):
            if pid and os.path.isfile(f"/mnt/disk/asfc/{pid}/store/mem.pack"):
                sandbox = f"/mnt/disk/asfc/{pid}"
                break
        if sandbox is None:
            print(f"WARN: no kept store for {fam} ({cell}); skipped")
            continue
        if not args.cumulative:
            mem_seen, file_seen = set(), set()
        print(f"[{fam}] {os.path.basename(cell)} store={sandbox}")
        per_ck = classify_cell(memsnap, store_dump, cell, sandbox,
                               mem_seen, file_seen)
        with open(os.path.join(cell, "recurrence.json"), "w") as f:
            json.dump(per_ck, f, indent=1)
        cells.append((f"{fam}:{short_name(cell)}", per_ck))

    if args.json:
        with open(args.json, "w") as f:
            json.dump({lbl: cks for lbl, cks in cells}, f, indent=1)

    # ---- report
    print(f"\n{'cell':<46} {'cks':>4} {'memRecur%':>9} {'memZero%':>8} "
          f"{'fileRecur%':>10}")
    for lbl, cks in cells:
        m_all = sum(c["mem_changed"] for c in cks) or 1
        m_rec = sum(c["mem_recurred"] for c in cks)
        m_zero = sum(c["mem_zero"] for c in cks)
        f_all = sum(c["file_recurred_bytes"] + c["file_new_bytes"] for c in cks) or 1
        f_rec = sum(c["file_recurred_bytes"] for c in cks)
        print(f"{lbl[:46]:<46} {len(cks):>4} {100*m_rec/m_all:>8.1f}% "
              f"{100*m_zero/m_all:>7.1f}% {100*f_rec/f_all:>9.1f}%")

    # ---- figure: per-cell stacked bars
    import matplotlib
    matplotlib.use("Agg")
    import matplotlib.pyplot as plt
    import numpy as np

    labels = []
    for lbl, _ in cells:
        fam, _, inst = lbl.partition(":")
        fshort = {"sweb": "sweb", "ta": "ta", "cg": "cg", "ab": "ab",
                  "tb": "tb"}.get(fam, fam)
        labels.append(f"{fshort}:{inst[:11]}")
    x = np.arange(len(labels))

    def mem_shares(key):
        return [100 * sum(c[key] for c in cks) /
                (sum(c["mem_changed"] for c in cks) or 1) for _, cks in cells]

    def file_shares(key):
        return [100 * sum(c[key] for c in cks) /
                (sum(c["file_recurred_bytes"] + c["file_new_bytes"] for c in cks) or 1)
                for _, cks in cells]

    fig, (axm, axf) = plt.subplots(1, 2, figsize=(7.0, 2.6))
    rec = mem_shares("mem_recurred")
    new = mem_shares("mem_new")
    zero = mem_shares("mem_zero")
    axm.bar(x, rec, label="recurred content", color="#4c9f70")
    axm.bar(x, new, bottom=rec, label="new content", color="#c25450")
    axm.bar(x, zero, bottom=[a + b for a, b in zip(rec, new)],
            label="zero pages", color="#b8b8b8")
    axm.set_xticks(x, labels, fontsize=6.5, rotation=20, ha="right")
    axm.set_ylabel("share of changed pages")
    axm.set_ylim(0, 100)
    axm.set_title("memory side")
    axm.legend(fontsize=7)

    f_rec = file_shares("file_recurred_bytes")
    f_new = file_shares("file_new_bytes")
    axf.bar(x, f_rec, label="recurred content", color="#4c9f70")
    axf.bar(x, f_new, bottom=f_rec, label="new content", color="#c25450")
    axf.set_xticks(x, labels, fontsize=6.5, rotation=20, ha="right")
    axf.set_ylabel("share of changed-file bytes")
    axf.set_ylim(0, 100)
    axf.set_title("file side")

    mode = "cross-sandbox cumulative" if args.cumulative else "within-lineage"
    fig.suptitle(f"dirty-set composition per checkpoint ({mode})", fontsize=9)
    fig.tight_layout()
    os.makedirs(os.path.dirname(args.out), exist_ok=True)
    fig.savefig(args.out)
    print(f"wrote {args.out}")


if __name__ == "__main__":
    main()
