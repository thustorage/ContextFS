#!/usr/bin/env python3
"""p65 — checkpoint-latency A/B at a pre-seeded 29 GB store (the gate14 v16
cumulative-mode tax): BEFORE (HEAD, p64) vs AFTER (periodic index-mem.snap
persist + shared live index). Protocol of p64 leg A: THIS process plays the
FC guest — one sealed-shape 4 GiB `guest_mem` memfd, MAP_SHARED, fully
resident — and `memsnap split --firecracker --live --pid <self> --memfd-fd
<n>` runs against a reflink copy of the v16 store.

Content (deterministic, seed 42; the p45 shape): 2 GiB of a 64 MiB pattern
repeated, 1 GiB of unique random 4 MiB slots, 1 GiB of present zeros.
Legs per side: full split (seeds the store with our chunks) -> (a)
incremental on the UNCHANGED memfd x3 (100% dedup hits) -> (b) incremental
with a fresh ~400 MiB re-randomized per rep x3 (parent always the full
manifest). --hash-threads 8. The index-mem.snap (mtime, size) is recorded
after every split to show the persist cadence.

Determinism oracle: both sides generate identical bytes, so every manifest
must match across binaries.

usage: python3 scripts/spike/p65-snap-cadence-ab.py --memsnap <path> \
         --store <dir> --tag <before|after> --out <dir>
"""
import argparse
import json
import mmap
import os
import random
import statistics
import subprocess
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


def log(msg):
    print(f"[p65 {time.strftime('%H:%M:%S')}] {msg}", flush=True)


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


def snap_state(store):
    p = Path(store) / "index-mem.snap"
    try:
        st = p.stat()
    except FileNotFoundError:
        return {"size": 0, "mtime_ns": 0}
    return {"size": st.st_size, "mtime_ns": st.st_mtime_ns}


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
    t0 = time.perf_counter()
    r = subprocess.run(cmd, pass_fds=(fd,), capture_output=True, text=True)
    wall_ms = (time.perf_counter() - t0) * 1e3
    if r.returncode != 0:
        raise AssertionError(f"split failed: {r.stderr}")
    m = r.stdout.strip()
    assert len(m) == 64, f"split stdout: {r.stdout!r}"
    return wall_ms, m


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
    snap0 = snap_state(args.store)
    log(f"index-mem.snap at start: {snap0['size']} B")

    fault_in(mm)
    w, m0 = split(args.memsnap, args.store, vmstate, os.getpid(), fd)
    rows.append({"leg": "full", "rep": 0, "wall_ms": round(w, 1), "manifest": m0,
                 "snap": snap_state(args.store)})
    log(f"full: {w:.0f} ms -> {m0[:12]}…")

    for rep in range(args.reps):
        fault_in(mm)
        w, m = split(args.memsnap, args.store, vmstate, os.getpid(), fd, parent=m0)
        assert m == m0, f"leg (a) rep {rep}: manifest != full ({m[:12]} vs {m0[:12]})"
        rows.append({"leg": "a-unchanged", "rep": rep, "wall_ms": round(w, 1),
                     "manifest": m, "snap": snap_state(args.store)})
        log(f"(a) inc-unchanged rep {rep}: {w:.0f} ms")

    for rep in range(args.reps):
        rerandomize(mm, rep)
        fault_in(mm)
        w, m = split(args.memsnap, args.store, vmstate, os.getpid(), fd, parent=m0)
        assert m != m0, "leg (b): manifest must differ from the unchanged full"
        rows.append({"leg": "b-dirty400M", "rep": rep, "wall_ms": round(w, 1),
                     "manifest": m, "snap": snap_state(args.store)})
        log(f"(b) inc-dirty400M rep {rep}: {w:.0f} ms")

    rec = {"tag": args.tag, "memsnap": str(args.memsnap), "store": str(args.store),
           "snap_start": snap0, "rows": rows}
    with open(out / f"results-{args.tag}.json", "w") as f:
        json.dump(rec, f, indent=1)
    for leg in ("a-unchanged", "b-dirty400M"):
        ws = [r["wall_ms"] for r in rows if r["leg"] == leg]
        log(f"{args.tag} {leg}: median {statistics.median(ws):.0f} ms  {ws}")


if __name__ == "__main__":
    main()
