#!/usr/bin/env python3
"""p67 — checkpoint-latency A/B for the size-proportional mem.idx merge lag
(the §4av residual): BEFORE (p66 binary: fixed 16 MiB lag) vs AFTER (p67:
max(4 MiB, table_bytes/16)). Protocol is p66's unchanged — THIS process
plays the FC guest (one sealed-shape 4 GiB `guest_mem` memfd, MAP_SHARED,
fully resident) and `memsnap split --firecracker --live --pid <self>
--memfd-fd <n>` runs against a copy of a gate store.

Stores (two cells, two independent copies each):
  control  — the v16 29 GB cumulative store (~6.2M-entry table; the p67
             rule lands at ~16.5 MiB ≈ the p66 constant: the NEUTRAL
             control — any regression here is the change, not the sizing).
             Its index-mem.snap makes the first split run the p66
             snap->idx migration identically on both sides.
  mid-band — the v18 6.8 GB cumulative store (57.9 MB mem.idx, ~1.3M
             entries: the 4 MiB floor regime — the §4au/§4av band where
             the fixed window's ~200 ms tail replay dominated).

Content (deterministic, seed 42; the p45 shape, unchanged): 2 GiB of a
64 MiB pattern repeated, 1 GiB of unique random 4 MiB slots, 1 GiB of
present zeros. Legs per side: full split -> (a) incremental on the
UNCHANGED memfd x3 (100% dedup hits — the quiet-checkpoint open replay
leg) -> (b) incremental with a fresh ~400 MiB re-randomized per rep x3
(the dirty-checkpoint merge-frequency leg). --hash-threads 8. mem.idx
(mtime, size) is recorded after every split to show the merge cadence;
the split child's peak RSS and the env-gated MemStore::open timing
(AGENTVFS_MEM_OPEN_TIMING=1) are recorded per split.

Determinism oracle: both sides generate identical bytes, so every manifest
must match across binaries.

usage: python3 scripts/spike/p67-merge-lag-ab.py --memsnap <path> \
         --store <dir> --tag <before|after> --out <dir>
"""
import argparse
import json
import mmap
import os
import random
import re
import statistics
import subprocess
import threading
import time
from pathlib import Path

PAGE = 4096
GRAN = 4 * 1024 * 1024  # dirty-set granularity (p45)
MEM_SIZE = 4 << 30
PATTERN_LEN = 64 * 1024 * 1024
UNIQUE_OFF = 2 << 30          # [2 GiB, 3 GiB): 256 unique 4 MiB slots
ZERO_OFF = 3 << 30            # [3 GiB, 4 GiB): present zeros
SEED = 42
VMSTATE = None                # set in main

OPEN_RE = re.compile(r"memstore open: ([0-9.]+) ms")


def log(msg):
    print(f"[p67 {time.strftime('%H:%M:%S')}] {msg}", flush=True)


def fill_guest():
    """Create + map + populate the 4 GiB guest_mem memfd; return (fd, mmap)."""
    fd = os.memfd_create("guest_mem", 0)
    os.ftruncate(fd, MEM_SIZE)
    mm = mmap.mmap(fd, MEM_SIZE, mmap.MAP_SHARED, mmap.PROT_READ | mmap.PROT_WRITE)
    rng = random.Random(SEED)
    pattern = rng.randbytes(PATTERN_LEN)
    for off in range(0, UNIQUE_OFF, PATTERN_LEN):  # 2 GiB of repeats
        mm[off:off + PATTERN_LEN] = pattern
    for i in range(256):                            # 1 GiB unique
        off = UNIQUE_OFF + i * GRAN
        mm[off:off + GRAN] = rng.randbytes(GRAN)
    mm[ZERO_OFF:MEM_SIZE] = bytes(MEM_SIZE - ZERO_OFF)  # present zeros
    mm.flush()
    return fd, mm


def rerandomize(mm, rep):
    """Leg (b)'s dirt: a fresh ~400 MiB across the unique region (seeded per
    rep so both sides dirty identical bytes)."""
    rng = random.Random(SEED + 1000 + rep)
    slots = rng.sample(range(256), 100)
    for s in slots:
        off = UNIQUE_OFF + s * GRAN
        mm[off:off + GRAN] = rng.randbytes(GRAN)
    mm.flush()


def fault_in(mm):
    """Re-touch every page (outside the timed window): the split's present
    set is mincore residency, and big-store reads would otherwise evict
    memfd pages between the fill and a later split — the present set must
    be all-pages on BOTH sides for the cross-binary manifest oracle."""
    n = 0
    chunk = PAGE << 4
    for off in range(0, MEM_SIZE, chunk):
        n += sum(mm[off:off + chunk:PAGE])  # one byte per page
    assert n >= 0


def idx_state(store):
    """The mem.idx cache state (plus whether the pre-p66 snap still exists)."""
    out = {"idx_size": 0, "idx_mtime_ns": 0, "snap_present": False}
    try:
        st = (Path(store) / "mem.idx").stat()
        out["idx_size"] = st.st_size
        out["idx_mtime_ns"] = st.st_mtime_ns
    except FileNotFoundError:
        pass
    out["snap_present"] = (Path(store) / "index-mem.snap").exists()
    return out


def poll_hwm(pid, sink):
    """Sample /proc/<pid>/status VmHWM until the child exits; record the
    last (peak) value seen. VmHWM is the process's high-water RSS — the
    index-residency evidence."""
    status = Path(f"/proc/{pid}/status")
    hwm = 0
    while True:
        try:
            for line in status.read_text().splitlines():
                if line.startswith("VmHWM:"):
                    hwm = int(line.split()[1])  # kB
                    break
        except (FileNotFoundError, ProcessLookupError):
            break
        if sink["done"]:
            break
        time.sleep(0.01)
    sink["hwm_kb"] = hwm


def split(memsnap, store, vmstate, pid, fd, parent=None):
    cmd = [memsnap, "split", "--firecracker",
           "--mem-file", "/dev/null",  # unused in --live
           "--vmstate", str(vmstate),
           "--store", str(store),
           "--fs-root", "none",
           "--live", "--pid", str(pid),
           "--memfd-fd", str(fd),
           "--mem-size", str(MEM_SIZE),
           "--hash-threads", "8"]
    if parent is not None:
        cmd += ["--incremental", "--parent-manifest", parent]
    env = dict(os.environ, AGENTVFS_MEM_OPEN_TIMING="1")
    t0 = time.perf_counter()
    proc = subprocess.Popen(cmd, pass_fds=(fd,), stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, text=True, env=env)
    sink = {"done": False, "hwm_kb": 0}
    poller = threading.Thread(target=poll_hwm, args=(proc.pid, sink), daemon=True)
    poller.start()
    out, err = proc.communicate()
    sink["done"] = True
    poller.join(timeout=2)
    wall_ms = (time.perf_counter() - t0) * 1e3
    if proc.returncode != 0:
        raise AssertionError(f"split failed: {err}")
    m = out.strip()
    assert len(m) == 64, f"split stdout: {out!r}"
    open_ms = None
    mo = OPEN_RE.search(err)
    if mo:
        open_ms = float(mo.group(1))
    return wall_ms, m, sink["hwm_kb"], open_ms


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--memsnap", required=True)
    ap.add_argument("--store", required=True)
    ap.add_argument("--tag", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--reps", type=int, default=3)
    args = ap.parse_args()
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    vmstate = out / "vmstate.bin"
    if not vmstate.exists():
        vmstate.write_bytes(random.Random(7).randbytes(8 * 1024 * 1024))

    fd, mm = fill_guest()
    log(f"guest_mem ready: 4 GiB, pid {os.getpid()}, fd {fd}")

    rows = []
    idx0 = idx_state(args.store)
    log(f"mem.idx at start: {idx0['idx_size']} B (snap present: {idx0['snap_present']})")

    fault_in(mm)
    w, m0, hwm, open_ms = split(args.memsnap, args.store, vmstate, os.getpid(), fd)
    rows.append({"leg": "full", "rep": 0, "wall_ms": round(w, 1), "manifest": m0,
                 "hwm_kb": hwm, "open_ms": open_ms, "idx": idx_state(args.store)})
    log(f"full: {w:.0f} ms -> {m0[:12]}… (open {open_ms} ms, hwm {hwm // 1024} MiB)")

    for rep in range(args.reps):
        fault_in(mm)
        w, m, hwm, open_ms = split(args.memsnap, args.store, vmstate, os.getpid(), fd, parent=m0)
        assert m == m0, f"leg (a) rep {rep}: manifest != full ({m[:12]} vs {m0[:12]})"
        rows.append({"leg": "a-unchanged", "rep": rep, "wall_ms": round(w, 1),
                     "manifest": m, "hwm_kb": hwm, "open_ms": open_ms,
                     "idx": idx_state(args.store)})
        log(f"(a) inc-unchanged rep {rep}: {w:.0f} ms (open {open_ms} ms, hwm {hwm // 1024} MiB)")

    for rep in range(args.reps):
        rerandomize(mm, rep)
        fault_in(mm)
        w, m, hwm, open_ms = split(args.memsnap, args.store, vmstate, os.getpid(), fd, parent=m0)
        assert m != m0, "leg (b): manifest must differ from the unchanged full"
        rows.append({"leg": "b-dirty400M", "rep": rep, "wall_ms": round(w, 1),
                     "manifest": m, "hwm_kb": hwm, "open_ms": open_ms,
                     "idx": idx_state(args.store)})
        log(f"(b) inc-dirty400M rep {rep}: {w:.0f} ms (open {open_ms} ms, hwm {hwm // 1024} MiB)")

    rec = {"tag": args.tag, "memsnap": str(args.memsnap), "store": str(args.store),
           "idx_start": idx0, "rows": rows}
    with open(out / f"results-{args.tag}.json", "w") as f:
        json.dump(rec, f, indent=1)
    for leg in ("a-unchanged", "b-dirty400M"):
        ws = [r["wall_ms"] for r in rows if r["leg"] == leg]
        hw = [r["hwm_kb"] for r in rows if r["leg"] == leg]
        op = [r["open_ms"] for r in rows if r["leg"] == leg and r["open_ms"] is not None]
        log(f"{args.tag} {leg}: wall median {statistics.median(ws):.0f} ms {ws} | "
            f"hwm median {int(statistics.median(hw))} kB | open median "
            f"{statistics.median(op) if op else 'n/a'} ms")


if __name__ == "__main__":
    main()
