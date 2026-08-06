# SPDX-License-Identifier: Apache-2.0
"""deltabox-sim component gates G1-G3 (spec:
docs/superpowers/specs/2026-08-06-deltabox-simulation-design.md).

G1 — fs backend: checkpoint/rollback correctness oracle (whole-tree hash),
     switch latency vs lower depth, write amplification (ext4 arm; the
     XFS+reflink arm is SKIP-stamped on hosts without an XFS-capable
     privileged mount path).
G2 — memory half: template-fork restore latency at benchmark RSS, heap
     consistency oracle, CRIU dump/lazy-restore round-trip (SKIP-stamped
     when criu is absent), async-warm CoW absorption.
G3 — coupling: A1-shaped held-fd/fresh-open probe across checkpoint +
     rollback, D2 frozen-layer mutation sweep.

Budgets arrive via env vars DBSIM_BUDGET_* (frozen in the gate bash
header from warmup evidence). Status vocabulary follows the parent spec:
ok | failed | cannot-express | paper-cited, plus skip for blocked arms
(gate11 dormant-arm precedent).
"""

import hashlib
import json
import os
import random
import shutil
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import criu_worker
from orchestrator import Orchestrator
from overlay_backend import OverlayBackend

BUDGET = {
    # G1: per-switch p50 us at depth <= 64 (D1-raw remount cost)
    "g1_switch_p50_us": int(os.environ.get("DBSIM_BUDGET_G1_SWITCH_P50_US", "20000")),
    # G2: fast-path restore p50 us (kill + fs switch || template fork + register)
    "g2_fast_restore_p50_us": int(os.environ.get("DBSIM_BUDGET_G2_FAST_P50_US", "40000")),
    # G2: async-warm must absorb at least this fraction of CoW faults
    "g2_warm_absorb_ratio": float(os.environ.get("DBSIM_BUDGET_G2_WARM_ABSORB", "0.3")),
}


def _p50(vals):
    vals = sorted(vals)
    return vals[len(vals) // 2] if vals else 0


def _tree_hash(path):
    h = hashlib.sha256()
    for dirpath, dirnames, filenames in os.walk(path):
        dirnames.sort()
        for fn in sorted(filenames):
            p = os.path.join(dirpath, fn)
            rel = os.path.relpath(p, path)
            try:
                with open(p, "rb") as fh:
                    data = fh.read()
            except (FileNotFoundError, IsADirectoryError):
                continue
            h.update(rel.encode())
            h.update(hashlib.sha256(data).digest())
    return h.hexdigest()


def _make_base(base, n_dirs=10, files_per_dir=20):
    rng = random.Random(7)
    for d in range(n_dirs):
        ddir = os.path.join(base, f"pkg{d}")
        os.makedirs(ddir, exist_ok=True)
        for f in range(files_per_dir):
            with open(os.path.join(ddir, f"mod{f}.py"), "wb") as fh:
                fh.write(rng.randbytes(rng.choice([1024, 4096, 16384])))


# ------------------------------------------------------------------- G1

def g1(root, out):
    rows, findings = [], []
    ok = True
    if os.path.exists(root):
        shutil.rmtree(root)
    os.makedirs(root)
    base_src = os.path.join(root, "base-src")
    _make_base(base_src)
    be = OverlayBackend(root, base_src)

    hashes = {}
    switch_us = []
    n_ckpt = 64
    for i in range(n_ckpt):
        label = f"k{i}"
        # mutate a few files through the live mount
        for j in range(3):
            p = os.path.join(be.ws, f"pkg{(i + j) % 10}", f"mod{(i * 3 + j) % 20}.py")
            with open(p, "ab") as fh:
                fh.write(os.urandom(256))
        with open(os.path.join(be.ws, f"progress-{i}.txt"), "w") as fh:
            fh.write(f"step {i}\n")
        switch_us.append(be.checkpoint(label))
        hashes[label] = _tree_hash(be.ws)

    # rollback correctness oracle: tree hash must return byte-identical
    for label in ("k0", "k17", "k32", "k63"):
        be.rollback(label)
        got = _tree_hash(be.ws)
        good = got == hashes[label]
        ok &= good
        rows.append({"verb": "g1-rollback-oracle", "latency_us": -1,
                     "status": "ok" if good else "failed",
                     "extra": json.dumps({"label": label})})

    # branch isolation: diverge from k10, then return
    be.rollback("k10")
    with open(os.path.join(be.ws, "branch-marker.txt"), "w") as fh:
        fh.write("branch b1\n")
    be.checkpoint("b1")
    be.rollback("k10")
    iso1 = not os.path.exists(os.path.join(be.ws, "branch-marker.txt"))
    be.rollback("b1")
    iso2 = os.path.exists(os.path.join(be.ws, "branch-marker.txt"))
    ok &= iso1 and iso2
    rows.append({"verb": "g1-branch-isolation", "latency_us": -1,
                 "status": "ok" if (iso1 and iso2) else "failed",
                 "extra": "{}"})

    # write amplification, ext4 arm: edit a 1 MiB file by N KiB, checkpoint,
    # measure store growth (full-file copy-up expected without reflink)
    big = os.path.join(be.ws, "big.bin")
    with open(big, "wb") as fh:
        fh.write(os.urandom(1 << 20))
    be.checkpoint("wa-base")
    amp = []
    for edit_kb in (1, 8, 32, 64, 256):
        before = be.storage_bytes()
        with open(big, "r+b") as fh:
            fh.seek(0)
            fh.write(os.urandom(edit_kb * 1024))
        be.checkpoint(f"wa-{edit_kb}")
        after = be.storage_bytes()
        amp.append({"edit_kb": edit_kb, "store_growth_bytes": after - before})
    findings.append({"arm": "G1", "claim": "write amplification (ext4 arm)",
                     "evidence": "measured", "note": json.dumps(amp)})
    findings.append({
        "arm": "G1", "claim": "XFS+reflink arm (paper Fig. 11 contrast)",
        "evidence": "skip",
        "note": "no XFS-capable mount path on host without root; needs "
                "privileged modprobe xfs + loop device (spec recon)"})

    p50 = _p50(switch_us)
    rows.append({"verb": "g1-switch-latency", "latency_us": p50,
                 "status": "ok" if p50 <= BUDGET["g1_switch_p50_us"] else "failed",
                 "extra": json.dumps({"depths": n_ckpt, "max_us": max(switch_us),
                                      "budget_p50_us": BUDGET["g1_switch_p50_us"]})})
    ok &= p50 <= BUDGET["g1_switch_p50_us"]
    be.close()
    return ok, rows, findings


# ------------------------------------------------------------------- G2

def g2(root, out, heap_mb=48, tpl_max=8, warm_cpu=None):
    rows, findings = [], []
    ok = True
    if os.path.exists(root):
        shutil.rmtree(root)
    base_src = os.path.join(root, "base-src")
    _make_base(base_src, n_dirs=4, files_per_dir=10)
    orch = Orchestrator(root, base_src, heap_mb=heap_mb, tpl_max=tpl_max,
                        warm_cpu=warm_cpu)
    orch.start()

    def row(verb, lat, status, extra):
        rows.append({"verb": verb, "latency_us": lat, "status": status,
                     "extra": json.dumps(extra)})

    # build checkpoints with heap divergence between them
    heap_hashes = {}
    labels = [f"m{i}" for i in range(6)]
    for i, label in enumerate(labels):
        orch.passthrough("dirty", {"mb": 4})
        heap_hashes[label] = orch.passthrough("heap-hash")["heap_sha256"]
        res = orch.checkpoint(label)
    row("g2-checkpoint-all", -1, "ok",
        {"criu": orch.use_criu,
         "criu_version": criu_worker.version() if orch.use_criu else None})

    # fast-path restore latency distribution + heap oracle
    fast_us = []
    for i in range(10):
        label = labels[i % len(labels)]
        t0 = time.monotonic_ns()
        r = orch.rollback(label)
        fast_us.append((time.monotonic_ns() - t0) // 1000)
        got = orch.passthrough("heap-hash")["heap_sha256"]
        good = got == heap_hashes[label] and r["path"] == "fast"
        ok &= good
        row("g2-fast-restore", fast_us[-1], "ok" if good else "failed",
            {"label": label, "path": r["path"]})
    p50 = _p50(fast_us)
    row("g2-fast-restore-p50", p50,
        "ok" if p50 <= BUDGET["g2_fast_restore_p50_us"] else "failed",
        {"budget_us": BUDGET["g2_fast_restore_p50_us"],
         "max_us": max(fast_us)})
    ok &= p50 <= BUDGET["g2_fast_restore_p50_us"]

    # async-warm absorption: restore, idle window, dirty; compare faults
    def dirty_faults(use_warm):
        orch.warm_cpu = warm_cpu if use_warm else None
        orch.rollback(labels[0])
        time.sleep(0.3)  # post-restore idle window (LLM-think stand-in)
        for w, _stats in orch._warm_threads:
            w.join(timeout=10)
        orch._warm_threads.clear()
        res = orch.passthrough("dirty", {"mb": 16})
        return res["minor_faults_delta"]

    if warm_cpu is not None:
        f_nowarm = dirty_faults(False)
        f_warm = dirty_faults(True)
        ratio = 1.0 - (f_warm / f_nowarm if f_nowarm else 1.0)
        good = ratio >= BUDGET["g2_warm_absorb_ratio"]
        ok &= good
        row("g2-async-warm", -1, "ok" if good else "failed",
            {"faults_nowarm": f_nowarm, "faults_warm": f_warm,
             "absorbed_ratio": round(ratio, 3),
             "budget": BUDGET["g2_warm_absorb_ratio"]})

    # slow path: evict the template, restore from the dump chain
    if orch.use_criu:
        victim = labels[2]
        orch._evict(victim)
        t0 = time.monotonic_ns()
        r = orch.rollback(victim)
        slow_us = (time.monotonic_ns() - t0) // 1000
        got = orch.passthrough("heap-hash")["heap_sha256"]
        good = got == heap_hashes[victim] and r["path"] == "slow"
        ok &= good
        row("g2-slow-restore", slow_us, "ok" if good else "failed",
            {"label": victim, "path": r["path"]})
        # refrozen template must exist now (paper's refill behavior)
        good2 = victim in orch.pool
        ok &= good2
        row("g2-slow-refreeze", -1, "ok" if good2 else "failed", {})
    else:
        row("g2-slow-restore", -1, "skip",
            {"note": "criu absent in image (R4); slow path untested"})
        findings.append({"arm": "G2", "claim": "CRIU slow path", "evidence": "skip",
                         "note": "criu unavailable in this environment"})

    findings.extend(orch.findings)
    orch.write_csvs(out)
    orch.close()
    return ok, rows, findings


# ------------------------------------------------------------------- G3

def g3(root, out, heap_mb=48):
    rows, findings = [], []
    ok = True
    if os.path.exists(root):
        shutil.rmtree(root)
    base_src = os.path.join(root, "base-src")
    _make_base(base_src, n_dirs=4, files_per_dir=10)
    orch = Orchestrator(root, base_src, heap_mb=heap_mb)
    orch.start()

    pattern_a = b"A" * 16384
    pattern_b = b"B" * 16384

    # file written immediately before the boundary + held fd across it
    orch.passthrough("write", {"path": "boundary.txt", "size_kb": 16,
                               "content": "A"})
    orch.passthrough("hold-open", {"path": "boundary.txt"})
    orch.checkpoint("g3c1")
    # post-checkpoint mutation of the same path
    orch.passthrough("write", {"path": "boundary.txt", "size_kb": 16,
                               "content": "B"})
    orch.rollback("g3c1")
    res = orch.passthrough("held-read", {"path": "boundary.txt"})
    good = res.get("match") is True
    ok &= good
    rows.append({"verb": "g3-a1-held-fd", "latency_us": -1,
                 "status": "ok" if good else "failed",
                 "extra": json.dumps(res)})

    # D2: frozen layers must be untouched after every checkpoint
    bad = orch.check_frozen_layers()
    ok &= bad == 0
    rows.append({"verb": "g3-d2-sweep", "latency_us": -1,
                 "status": "ok" if bad == 0 else "failed",
                 "extra": json.dumps({"violations": bad})})

    findings.extend(orch.findings)
    orch.write_csvs(out)
    orch.close()
    return ok, rows, findings


# ------------------------------------------------------------------- main

def main():
    import argparse
    ap = argparse.ArgumentParser()
    ap.add_argument("gate", choices=["g1", "g2", "g3", "all"])
    ap.add_argument("--root", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--heap-mb", type=int, default=48)
    ap.add_argument("--tpl-max", type=int, default=8)
    ap.add_argument("--warm-cpu", type=int, default=None)
    args = ap.parse_args()

    os.makedirs(args.out, exist_ok=True)
    all_ok, all_rows, all_findings = True, [], []
    gates = ["g1", "g2", "g3"] if args.gate == "all" else [args.gate]
    for g in gates:
        groot = os.path.join(args.root, g)
        if g == "g1":
            ok, rows, findings = g1(groot, args.out)
        elif g == "g2":
            ok, rows, findings = g2(groot, args.out, heap_mb=args.heap_mb,
                                    tpl_max=args.tpl_max, warm_cpu=args.warm_cpu)
        else:
            ok, rows, findings = g3(groot, args.out, heap_mb=args.heap_mb)
        all_ok &= ok
        all_rows.extend({"gate": g, **r} for r in rows)
        all_findings.extend({"gate": g, **f} for f in findings)
        print(f"[{g}] {'PASS' if ok else 'FAIL'}")

    with open(os.path.join(args.out, "gate-rows.json"), "w") as fh:
        json.dump(all_rows, fh, indent=1)
    with open(os.path.join(args.out, "gate-findings.json"), "w") as fh:
        json.dump(all_findings, fh, indent=1)
    print("GATE", "PASS" if all_ok else "FAIL")
    return 0 if all_ok else 1


if __name__ == "__main__":
    sys.exit(main())
