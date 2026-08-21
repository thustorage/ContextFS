#!/usr/bin/env python3
"""p49 — STALE-INHERIT ORACLE for the live split (p48's unrefuted caveat).

THE QUESTION: can an incremental live split actually inherit a STALE
chunk? Scenario: parent checkpoint M0 → guest re-dirties page S (new
content B) → host pressure evicts S to swap → S STILL swapped at split
time → the live split's mincore walk reports S absent → S inherits M0's
chunk (content A) → M1 silently carries STALE bytes for S.

THE METHOD FIX (the whole point): a FAULT-FREE presence oracle —
/proc/<fc-pid>/pagemap bit 63 (present) / bit 62 (swapped). Reading
pagemap touches no pages. The DRIVER (FC's ancestor; yama=1 permits
PTRACE_MODE_READ) reads it directly. NOTHING may call mincore or pread
on S before both capture arms have run — p48's census helpers re-faulted
pages and that is the confound this spike removes.

Protocol (fs arm, 4 GiB agentvfs-shape VM, patched FC a6d4e8f7):
  1. boot; quiescent guest; parse guest_mem tiling (vbase per region)
  2. guest writes marker A at /shm/stale.bin (S) and C0 at /shm/ctrl.bin
     (S2); parent checkpoint M0 (live, parentless); join M0 → S, S2 slots
     (page-aligned magic search); assert both resident per pagemap
  3. guest re-dirties S→B and S2→C1 IN PLACE (conv=notrunc) + ~1.5 GiB of
     mass; assert S/S2 still resident (validates the slots held)
  4. hog pressure until pagemap shows S NOT present (poll per GiB;
     MemAvailable guard); then guest cats ctrl.bin (faults S2 back in)
  5. pause; assert S absent ∧ S2 present — the pause must not fault S
  6. SAME paused instant, in order (each step pagemap-verified):
       ARM1 live:  state-only create + `memsnap split --live
                   --incremental --parent M0` → M1_live   (must NOT fault S)
       ARM2 stock: FC Diff create (mem file, mincore fallback) + file
                   incremental split → M1_stock            (the twin)
       ARM4 prefault (p56): the fix itself — `memsnap prefault-plan`
                   (safe absent set, size-gated) → PUT /vm/pre-fault-memory
                   → S re-verifies PRESENT → live incremental split →
                   M1_prefault (must be FRESH). AFTER ARM2 so both STALE
                   references capture the pristine absent-S instant;
                   BEFORE ARM3 — the pread faults S in, voiding the
                   reproduction.
       ARM3 pread: fix emulation — build a mem file by preading EVERY
                   slot off the memfd (a swapped slot faults in WITH ITS
                   CORRECT CONTENT; a shmem hole reads zeros without
                   instantiating) + file incremental split → M1_pread
  7. resume; oracle: join each M1, read slot S and S2 bytes;
     STALE = A (parent bytes), FRESH = B (new dirt); control S2 must be
     C1 in every arm. Triangle: after the arms, deliberately fault S via
     the brokered mapping — the live memory MUST read B (the dirt was
     there all along; only the capture skipped it).
  8. teardown; P49_VERDICT json

If S cannot be held swapped through the arms (something always faults
it), that is REPORTED as the answer with the faulting step identified —
a refutation-by-mechanism, not a failure.

Usage: python3 scripts/spike/p49-stale-inherit-oracle.py [--out DIR]
Host otherwise idle; no leftover firecracker/nydusd/memsnap.
"""
import argparse
import ctypes
import json
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

PAGE = 4096
MEM_MIB = 4096
MEM_SIZE = MEM_MIB * 1024 * 1024
SLOTS = MEM_SIZE // PAGE

ROOT = Path(__file__).resolve().parent.parent.parent
FC = ROOT / "thirdparty/firecracker/build/cargo_target/debug/firecracker"
NYDUSD = ROOT / "target/release/nydusd"
MEMSNAP = ROOT / "target/release/memsnap"
FIX = Path("/mnt/disk/agentstate/fc-fixture")
IID = "fsdig8__pytest-5631"

SYS_pidfd_open = 434
SYS_pidfd_getfd = 438
libc = ctypes.CDLL(None, use_errno=True)
libc.syscall.restype = ctypes.c_long
libc.mmap.restype = ctypes.c_void_p
libc.mmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int,
                      ctypes.c_int, ctypes.c_int, ctypes.c_ssize_t]
MAP_FAILED = ctypes.c_void_p(-1).value


def log(msg):
    print(f"[p49 {time.strftime('%H:%M:%S')}] {msg}", flush=True)


def check(cond, msg):
    if not cond:
        raise AssertionError(msg)


def syscall(nr, *args):
    ctypes.set_errno(0)
    r = libc.syscall(ctypes.c_long(nr), *(ctypes.c_long(a) for a in args))
    if r < 0:
        e = ctypes.get_errno()
        raise OSError(e, os.strerror(e), f"syscall({nr})")
    return int(r)


def pidfd_open(pid):
    return syscall(SYS_pidfd_open, pid, 0)


def pidfd_getfd(pidfd, fd):
    return syscall(SYS_pidfd_getfd, pidfd, fd, 0)


def parse_guest_mem(fc_pid):
    """[(file_off, len, vbase)] — the tiling rule, vbase for pagemap."""
    spans = []
    for line in Path(f"/proc/{fc_pid}/maps").read_text().splitlines():
        cols = line.split()
        if len(cols) < 6 or " ".join(cols[5:]) != "/memfd:guest_mem (deleted)":
            continue
        lo, hi = (int(x, 16) for x in cols[0].split("-"))
        spans.append((int(cols[2], 16), hi - lo, int(cols[4]), lo))
    check(spans, "no guest_mem mappings")
    check(len({s[2] for s in spans}) == 1, "guest_mem spans multiple inodes")
    spans.sort()
    tiled = 0
    for off, ln, _ino, _vb in spans:
        check(off == tiled, f"tiling broken at {off:#x} (want {tiled:#x})")
        tiled += ln
    check(tiled == MEM_SIZE, f"tile {tiled:#x} != mem_size {MEM_SIZE:#x}")
    return spans


def broker_memfd(fc_pid):
    spans = parse_guest_mem(fc_pid)
    fdno = None
    for ent in os.listdir(f"/proc/{fc_pid}/fd"):
        try:
            if os.readlink(f"/proc/{fc_pid}/fd/{ent}") == "/memfd:guest_mem (deleted)":
                fdno = int(ent)
                break
        except OSError:
            continue
    check(fdno is not None, "no guest_mem fd in FC's table")
    pidfd = pidfd_open(fc_pid)
    try:
        memfd = pidfd_getfd(pidfd, fdno)
    finally:
        os.close(pidfd)
    return memfd, spans


class Pagemap:
    """FAULT-FREE presence oracle. TWO views, and the distinction is the
    spike's finding: for shmem, /proc/<pid>/pagemap bit 63 tracks the
    target's PTEs (absent after MADV_DONTNEED/swap), while mincore(2)
    tracks the PAGE-CACHE page (the writeback image) — they disagree on
    clean-dropped shmem (measured: dontneed → pagemap F, mincore T).
    THE SPLIT READS MINCORE, so `mcore()` below is the oracle that
    predicts the split's behavior. Neither call faults pages; faults
    only come from CONTENT reads (pread/memmove) — which this spike
    never does on S before the arms run.
    (pagemap kept for the timeline: PTE-view evidence of swap-out.)"""
    def __init__(self, pid, memfd, spans):
        self.fd = os.open(f"/proc/{pid}/pagemap", os.O_RDONLY)
        self.memfd = memfd
        self.spans = spans
        libc.mincore.argtypes = [ctypes.c_void_p, ctypes.c_size_t,
                                 ctypes.POINTER(ctypes.c_ubyte)]

    def entry(self, vaddr):
        e = int.from_bytes(os.pread(self.fd, 8, (vaddr // PAGE) * 8), "little")
        return bool(e >> 63 & 1), bool(e >> 62 & 1)

    def mcore(self, slot):
        """mincore on a THROWAWAY RO mapping of the slot's page: never
        faults (mincore has no fault semantics), page-cache view — the
        same view `memsnap split --live` walks."""
        off = slot * PAGE
        for ro, ln, _ino, _vb in self.spans:
            if ro <= off < ro + ln:
                a = libc.mmap(None, PAGE, 1, 1, self.memfd, off)
                check(a not in (None, MAP_FAILED), "mcore mmap failed")
                v = (ctypes.c_ubyte * 1)()
                r = libc.mincore(ctypes.c_void_p(a), PAGE, v)
                libc.munmap(ctypes.c_void_p(a), PAGE)
                check(r == 0, "mcore mincore failed")
                return bool(v[0] & 1)
        raise AssertionError(f"slot {slot} outside the tiling")

    def census(self, spans):
        """(present, swapped) page counts over the guest_mem tiling —
        8 MB of pagemap reads, zero faults."""
        present = swapped = 0
        for off, ln, _ino, vbase in spans:
            n = ln // PAGE
            got = 0
            while got < n:
                chunk = min(65536, n - got)
                buf = os.pread(self.fd, chunk * 8, ((vbase // PAGE) + got) * 8)
                for i in range(0, len(buf), 8):
                    e = int.from_bytes(buf[i:i + 8], "little")
                    if e >> 63 & 1:
                        present += 1
                    elif e >> 62 & 1:
                        swapped += 1
                got += chunk
        return present, swapped

    def close(self):
        os.close(self.fd)


def slot_vaddr(slot, spans):
    off_target = slot * PAGE
    for off, ln, _ino, vbase in spans:
        if off <= off_target < off + ln:
            return vbase + (off_target - off)
    raise AssertionError(f"slot {slot} outside the tiling")


def slot_gpa(slot):
    """memfd-offset slot → guest-physical address for this spike's x86_64
    two-region shape (MEM_MIB 4096: region 0 = GPA [0, 3 GiB) at memfd
    offset 0, region 1 = GPA [4 GiB, 5 GiB) at offset 3 GiB — the
    arch_memory_regions rule; the [3 GiB, 4 GiB) MMIO32 hole sits between).
    The prefault API speaks GPAs; the census slots are memfd offsets."""
    off = slot * PAGE
    return off if off < 3 * 1024 ** 3 else off + 1024 ** 3


class Hog:
    """p48's anon-memory hog: calloc+touch 1 GiB steps, hold."""
    def __init__(self, cap_gib=48):
        self.cap_gib = cap_gib
        self.proc = None
        self.gib = 0

    def start(self):
        code = ("import sys,time\n"
                "held=b''\n"
                "step=1<<30\n"
                "for g in range(int(sys.argv[1])):\n"
                "    b=bytearray(step)\n"
                "    for i in range(0,step,4096):\n"
                "        b[i]=1\n"
                "    held+=b\n"          # accumulate: freed GiBs = no pressure
                "    print('HOG',g+1,flush=True)\n"
                "    time.sleep(0.5)\n"
                "time.sleep(3600)\n")
        self.proc = subprocess.Popen([sys.executable, "-c", code, str(self.cap_gib)],
                                     stdout=subprocess.PIPE, text=True)
        return self.proc

    def press_until(self, done, note=""):
        """Step until done() (called after each GiB) or the OOM guard."""
        t0 = time.time()
        while True:
            line = self.proc.stdout.readline()
            if not line:
                break
            line = line.strip()
            if line.startswith("HOG "):
                self.gib = int(line.split()[1])
                avail = int(next(l for l in open("/proc/meminfo")
                                 if l.startswith("MemAvailable:")).split()[1]) // 1024
                if avail < 2048:
                    log(f"hog {self.gib} GiB — MemAvailable {avail} MiB, "
                        "stopping (OOM guard)")
                    return False
                if done():
                    log(f"hog done at {self.gib} GiB "
                        f"({time.time()-t0:.0f}s) {note}")
                    return True
        return False

    def stop(self):
        if self.proc and self.proc.poll() is None:
            self.proc.kill()
            self.proc.wait(timeout=10)


def vm_swap_kb(pid):
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        if line.startswith("VmSwap:"):
            return int(line.split()[1])
    return 0


def swap_state(pid):
    """p56b swap-accounting evidence, all views at one instant:
    - global: /proc/meminfo SwapTotal−SwapFree (allocated swap slots)
      and /proc/swaps' per-device Used sum — the counter the proof reads
      (measured identical to the kB at every timeline point);
    - per-process: /proc/<pid>/status VmSwap and the guest_mem VMAs'
      smaps Swap: sum — the attribution views. Measured (p56b run):
      VmSwap stays ~flat (264–996 kB) while the global counter moves
      4.2→6.4 GiB — the EPT-dirtied class has no host PTE, so per-
      process counters cannot name it — while smaps' guest_mem Swap:
      field DOES carry the evicted shmem mass (0 → 840 MiB, −4 kB on
      the control fault-back; a possible VM-scoped refinement, needs
      the ancestor's smaps read). The GLOBAL counter stays the sound
      signal: one read, no per-VMA parse, no brokering."""
    total = free = None
    for l in open("/proc/meminfo"):
        if l.startswith("SwapTotal:"):
            total = int(l.split()[1])
        elif l.startswith("SwapFree:"):
            free = int(l.split()[1])
    used = (total or 0) - (free or 0)
    devs = []
    for l in open("/proc/swaps").read().splitlines()[1:]:
        cols = l.split()
        if len(cols) >= 4:
            devs.append((cols[0], cols[1], cols[2], int(cols[3])))  # file,type,sizeK,usedK
    smaps_swap = 0
    in_guest = False
    for line in Path(f"/proc/{pid}/smaps").read_text().splitlines():
        cols = line.split()
        if cols and "-" in cols[0] and len(cols) >= 6:
            # a mapping header line — the next Swap: lines belong to it
            in_guest = "guest_mem" in line
        elif in_guest and line.startswith("Swap:"):
            smaps_swap += int(line.split()[1])
    return {"meminfo_used_kb": used, "meminfo_total_kb": total,
            "swaps_used_kb": sum(d[3] for d in devs),
            "vm_swap_kb": vm_swap_kb(pid), "smaps_guest_swap_kb": smaps_swap}


def mem_avail_mib():
    for l in open("/proc/meminfo"):
        if l.startswith("MemAvailable:"):
            return int(l.split()[1]) // 1024
    return 0


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", default="/mnt/disk/agentstate/p49-stale")
    args = ap.parse_args()

    for name in ("firecracker", "nydusd", "memsnap"):
        r = subprocess.run(["pgrep", "-x", name], capture_output=True)
        check(r.returncode != 0, f"leftover {name} — kill it first")

    out = Path(args.out)
    shutil.rmtree(out, ignore_errors=True)
    out.mkdir(parents=True)
    store = out / "memstore"
    store.mkdir()
    (store / "version").write_bytes(b"2\n")

    # ---- boot (the p48 shape: nydusd + FC + console-fifo shell) ---------
    cfg = {
        "version": 2,
        "backend": {"type": "localfs",
                    "localfs": {"dir": str(FIX / IID / "blobs")}},
        "cache": {"type": "blobcache", "compressed": False, "validate": False,
                  "filecache": {"work_dir": str(out / "cache")}},
        "rafs": {"mode": "direct", "validate": False, "enable_xattr": True},
        "agentvfs": {"store": str(out / "store"), "branch": "main",
                     "dax": False, "entry_timeout_secs": 1.0,
                     "attr_timeout_secs": 1.0},
    }
    (out / "cfg.json").write_text(json.dumps(cfg))
    nydusd = subprocess.Popen(
        [str(NYDUSD), "virtiofs", "--sock", str(out / "vhost.sock"),
         "--rlimit-nofile", "0", "--apisock", str(out / "api.sock"),
         "--log-file", str(out / "nydusd.log"), "--config", str(out / "cfg.json"),
         "--bootstrap", str(FIX / IID / "boot.rafs")],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(150):
        if (out / "api.sock").exists():
            break
        time.sleep(0.2)
    check((out / "api.sock").exists(), "nydusd never came up")

    irfs = out / "irfs"
    shutil.copytree(FIX / "irfs-block-overlay", irfs)
    (irfs / "init").write_text(
        "#!/bin/busybox sh\n"
        "/bin/busybox --install -s /bin\n"
        "mkdir -p /proc /sys /dev /shm\n"
        "mount -t proc proc /proc\n"
        "mount -t sysfs sysfs /sys\n"
        "mount -t devtmpfs devtmpfs /dev\n"
        "mount -t tmpfs tmpfs /shm\n"
        "echo P49_BOOTED\n"
        "exec /bin/sh\n")
    (irfs / "init").chmod(0o755)
    with open(out / "irfs.cpio.gz", "wb") as f:
        subprocess.run(["sh", "-c",
                       f"cd {irfs} && find . | cpio -o -H newc --quiet | gzip"],
                       stdout=f, check=True)

    fifo = out / "fifo"
    os.mkfifo(fifo)
    ffd = os.open(fifo, os.O_RDWR | os.O_NONBLOCK)
    guest_log = open(out / "guest.log", "ab", buffering=0)
    fc_log = open(out / "fc.log", "ab", buffering=0)
    fc = subprocess.Popen(
        [str(FC), "--api-sock", str(out / "fc.sock"), "--id", f"p49-{os.getpid()}"],
        stdin=ffd, stdout=guest_log, stderr=fc_log, cwd=out)

    def fcapi(method, path, body=None):
        cmd = ["curl", "-sS", "--unix-socket", str(out / "fc.sock"),
               "-X", method, "-H", "Content-Type: application/json"]
        if body is not None:
            cmd += ["--data-raw", json.dumps(body)]
        cmd += [f"http://localhost{path}"]
        r = subprocess.run(cmd, capture_output=True, text=True)
        check(r.returncode == 0, f"fc {method} {path}: {r.stderr}")
        return r.stdout

    def gcmd(marker, line, timeout=120):
        g = (out / "guest.log").read_text(errors="replace")
        before = g.count(f"{marker}_")
        os.write(ffd, f"{line}; echo {marker}_$?\n".encode())
        t0 = time.time()
        while time.time() - t0 < timeout:
            g = (out / "guest.log").read_text(errors="replace")
            if g.count(f"{marker}_") > before + 1:
                return
            time.sleep(0.3)
        raise TimeoutError(f"guest never answered {marker}")

    def marker_write(tag, path, notrunc):
        """Write 4 KiB of urandom at `path` (in place when notrunc) and
        report its first 32 bytes back over the console."""
        nt = "conv=notrunc " if notrunc else ""
        gcmd(f"P49_W{tag}",
             f"dd if=/dev/urandom of={path} bs=4096 count=1 {nt}status=none; sync")
        os.write(ffd, f"echo P49_MAGIC{tag}_BEGIN\n".encode())
        os.write(ffd, f"head -c 32 {path} | od -An -tx1 -v\n".encode())
        os.write(ffd, f"echo P49_MAGIC{tag}_END\n".encode())
        t0 = time.time()
        while time.time() - t0 < 30:
            g = (out / "guest.log").read_text(errors="replace")
            m = g.rfind(f"P49_MAGIC{tag}_BEGIN")
            e = g.find(f"P49_MAGIC{tag}_END", m)
            if m >= 0 and e > m:
                rows = []
                for ln in g[m:e].splitlines()[1:]:
                    toks = ln.replace("~ #", "").split()
                    if toks and all(len(t) == 2 and int(t, 16) >= 0 for t in toks):
                        rows.append("".join(toks))
                if rows:
                    return bytes.fromhex("".join(rows))
            time.sleep(0.3)
        raise TimeoutError(f"magic {tag} never reported")

    def run_split(argv, pass_fds=()):
        r = subprocess.run([str(MEMSNAP)] + argv, pass_fds=pass_fds,
                           capture_output=True, text=True)
        check(r.returncode == 0 and len(r.stdout.strip()) == 64,
              f"memsnap {' '.join(argv[:3])}… failed: {r.stderr[:400]}")
        return r.stdout.strip()

    def join(m, name):
        p = out / name
        subprocess.run([str(MEMSNAP), "join", "--firecracker",
                        "--manifest", m, "--store", str(store), "--out", str(p)],
                       check=True, capture_output=True, text=True)
        return p

    def read_slot(join_path, slot):
        with open(join_path, "rb") as f:
            f.seek(slot * PAGE)
            return f.read(32)

    results = {"timeline": []}
    memfd = None
    try:
        for _ in range(100):
            if (out / "fc.sock").exists():
                break
            time.sleep(0.1)
        check((out / "fc.sock").exists(), "fc.sock never appeared")
        fcapi("PUT", "/machine-config", {"vcpu_count": 2, "mem_size_mib": MEM_MIB})
        fcapi("PUT", "/boot-source", {
            "kernel_image_path": str(FIX / "vmlinuz-dax"),
            "initrd_path": str(out / "irfs.cpio.gz"),
            "boot_args": "console=ttyS0 reboot=k panic=1 quiet loglevel=3"})
        fcapi("PUT", "/fs/agentvfs",
              {"fs_id": "agentvfs", "socket": str(out / "vhost.sock"),
               "tag": "agentvfs"})
        fcapi("PUT", "/actions", {"action_type": "InstanceStart"})
        t0 = time.time()
        while time.time() - t0 < 180:
            if b"P49_BOOTED" in (out / "guest.log").read_bytes():
                break
            time.sleep(0.2)
        check(b"P49_BOOTED" in (out / "guest.log").read_bytes(),
              "guest never booted")
        time.sleep(1)

        memfd, spans = broker_memfd(fc.pid)
        pm = Pagemap(fc.pid, memfd, spans)

        def s_state(slot):
            return pm.entry(slot_vaddr(slot, spans))

        def note(what):
            # both views per step: pagemap (PTE view: did it swap out?) and
            # mcore (page-cache view: what will the split SEE?) — plus the
            # p56b swap-accounting views (global counter vs per-process
            # attribution; see swap_state)
            p, sw = s_state(S_slot) if S_slot is not None else (None, None)
            c, cw = s_state(S2_slot) if S2_slot is not None else (None, None)
            sm = pm.mcore(S_slot) if S_slot is not None else None
            cm = pm.mcore(S2_slot) if S2_slot is not None else None
            row = {"step": what, "S_present": p, "S_swapped": sw,
                   "S2_present": c, "S2_swapped": cw,
                   "S_mincore": sm, "S2_mincore": cm,
                   "vm_swap_kb": vm_swap_kb(fc.pid)}
            row.update(swap_state(fc.pid))
            results["timeline"].append(row)
            log(f"{what}: S(pagemap={p},mincore={sm}) "
                f"S2(pagemap={c},mincore={cm}) VmSwap={row['vm_swap_kb']}kB "
                f"swap: global={row['meminfo_used_kb']}kB "
                f"swaps={row['swaps_used_kb']}kB smaps={row['smaps_guest_swap_kb']}kB")
            return row

        # -- 2. markers + parent checkpoint M0 ----------------------------
        # NOTE on slot identification: the magic bytes exist in guest RAM in
        # MORE than one page — the tmpfs file page AND transient pipe/stdio
        # copies from the od report (freed once od exits; pagemap then shows
        # them not-present like any swapped page, and a guest re-read never
        # faults them). p48's "first aligned match" could pick either. The
        # FILE page is identified deterministically here as the page whose
        # CONTENT TRANSITIONS: it holds A in M0 and B in M0b (the in-place
        # re-dirty); stale pipe copies keep their old magic forever.
        A = marker_write("A", "/shm/stale.bin", notrunc=False)
        C0 = marker_write("C0", "/shm/ctrl.bin", notrunc=False)
        log(f"magic A {A.hex()[:24]}… C0 {C0.hex()[:24]}…")
        fcapi("PATCH", "/vm", {"state": "Paused"})
        try:
            fcapi("PUT", "/snapshot/create",
                  {"snapshot_path": str(out / "s0.vmstate"),
                   "snapshot_type": "Diff"})
            M0 = run_split(["split", "--firecracker", "--live",
                            "--pid", str(fc.pid), "--memfd-fd", str(memfd),
                            "--mem-size", str(MEM_SIZE),
                            "--vmstate", str(out / "s0.vmstate"),
                            "--store", str(store), "--fs-root", "none"],
                           pass_fds=(memfd,))
        finally:
            fcapi("PATCH", "/vm", {"state": "Resumed"})
        log(f"M0 {M0[:16]}")
        j0 = join(M0, "join-M0.mem")

        # in-place re-dirty: the file pages transition A->B, C0->C1
        B = marker_write("B", "/shm/stale.bin", notrunc=True)
        C1 = marker_write("C1", "/shm/ctrl.bin", notrunc=True)
        fcapi("PATCH", "/vm", {"state": "Paused"})
        try:
            fcapi("PUT", "/snapshot/create",
                  {"snapshot_path": str(out / "s0b.vmstate"),
                   "snapshot_type": "Diff"})
            M0b = run_split(["split", "--firecracker", "--live",
                             "--pid", str(fc.pid), "--memfd-fd", str(memfd),
                             "--mem-size", str(MEM_SIZE),
                             "--vmstate", str(out / "s0b.vmstate"),
                             "--store", str(store), "--fs-root", "none"],
                           pass_fds=(memfd,))
        finally:
            fcapi("PATCH", "/vm", {"state": "Resumed"})
        j0b = join(M0b, "join-M0b.mem")

        def slots_with(path, magic):
            out_slots = set()
            with open(path, "rb") as f:
                base = 0
                while True:
                    buf = f.read(16 * 1024 * 1024)
                    if not buf:
                        break
                    idx = buf.find(magic)
                    while idx >= 0:
                        if (base + idx) % PAGE == 0:
                            out_slots.add((base + idx) // PAGE)
                        idx = buf.find(magic, idx + 1)
                    base += len(buf)
            return out_slots

        sA, sB = slots_with(j0, A), slots_with(j0b, B)
        sC0, sC1 = slots_with(j0, C0), slots_with(j0b, C1)
        S_set, S2_set = sA & sB, sC0 & sC1
        check(len(S_set) == 1, f"S ambiguous/absent: A-slots {sA}, B-slots {sB}")
        check(len(S2_set) == 1, f"S2 ambiguous/absent: C0-slots {sC0}, C1-slots {sC1}")
        S_slot, S2_slot = S_set.pop(), S2_set.pop()
        del j0, j0b
        log(f"S=slot {S_slot} (of {len(sA)} A-candidates)  "
            f"S2=slot {S2_slot} (of {len(sC0)} C0-candidates) — file pages "
            "identified by content transition")
        note("after-M0")

        # -- 3. mass dirty (the re-dirty already happened in step 2) ------
        gcmd("P49_MASS",
             "i=0; while [ $i -lt 48 ]; do dd if=/dev/urandom of=/shm/m$i "
             "bs=1M count=32 status=none; i=$((i+1)); done; sync", timeout=300)
        r = note("after-re-dirty")
        check(r["S_mincore"] and r["S2_mincore"],
              "file pages not mincore-present after the mass dirty "
              "(tmpfs pages should be stable)")

        # -- 3b. p56b NO-PRESSURE CONTROL (the swap-evidence proof) -------
        # The stale-inherit hazard requires swap; the p56b plan reads the
        # GLOBAL counter first. This control (S resident, no pressure)
        # verifies the decision matches the counter, whichever way the
        # host reads: clean (≤ floor, default 0) → the sanctioned empty
        # plan + proof=swap-clean scope=…; in use → the census runs and
        # emits ranges. p56c: the guest-scoped refinement — on THIS host the
        # global counter is always dirty (~4 GiB of standing daemon
        # swap), so the live assertion is scope=guest: the guest's own
        # smaps sum (S resident → 0 kB) must fire the empty plan where
        # global alone would NOT have (the whole point of p56c). A
        # synthetic clean /proc (AGENTVFS_PREFAULT_PROC_ROOT,
        # the RBAPPLY_PROC house pattern — test-only override, set for
        # this ONE subprocess) still proves the global wiring fires.
        # Finally a split at this instant: with S resident the split is
        # FRESH with or without the pre-fault leg — abstention is safe.
        def run_plan(extra_env=None):
            env = dict(os.environ)
            if extra_env:
                env.update(extra_env)
            smaps_fd = os.open(f"/proc/{fc.pid}/smaps", os.O_RDONLY)
            try:
                return subprocess.run(
                    [str(MEMSNAP), "prefault-plan", "--firecracker",
                     "--pid", str(fc.pid),
                     "--memfd-fd", str(memfd),
                     "--mem-size", str(MEM_SIZE),
                     "--pagemap-fd", str(pm.fd),
                     "--smaps-fd", str(smaps_fd),
                     "--parent-manifest", M0b, "--store", str(store)],
                    pass_fds=(memfd, pm.fd, smaps_fd),
                    capture_output=True, text=True, env=env)
            finally:
                os.close(smaps_fd)
        fcapi("PATCH", "/vm", {"state": "Paused"})
        try:
            ctrl = swap_state(fc.pid)
            floor_kb = 0  # AGENTVFS_PREFAULT_SWAP_FLOOR_MIB unset → 0
            check("AGENTVFS_PREFAULT_SWAP_FLOOR_MIB" not in os.environ,
                  "oracle floor must be the 0 default")
            plan0 = run_plan()
            check(plan0.returncode == 0,
                  f"no-pressure control plan failed: {plan0.stderr[:300]}")
            clean_global = "proof=swap-clean scope=global" in plan0.stderr
            clean_guest = "proof=swap-clean scope=guest" in plan0.stderr
            in_use0 = "proof=swap-in-use" in plan0.stderr
            check((clean_global + clean_guest + in_use0) == 1,
                  f"plan stderr proves exactly one way: {plan0.stderr[:300]}")
            # the decision must match the counters: global clean →
            # scope=global; global dirty but the guest's own sum clean →
            # scope=guest (p56c — the daemon swap is not the guest's);
            # guest dirty too → swap-in-use and the census runs
            global_clean = ctrl["meminfo_used_kb"] <= floor_kb
            guest_clean = ctrl["smaps_guest_swap_kb"] <= floor_kb
            check(clean_global == global_clean,
                  f"scope=global must fire iff the global counter is clean "
                  f"(used {ctrl['meminfo_used_kb']} kB)")
            check(clean_guest == (not global_clean and guest_clean),
                  "the guest-scoped proof must fire iff global is dirty "
                  f"and the guest sum is clean (global "
                  f"{ctrl['meminfo_used_kb']} kB, guest smaps "
                  f"{ctrl['smaps_guest_swap_kb']} kB)")
            check(in_use0 == (not global_clean and not guest_clean),
                  "swap-in-use must mean BOTH counters read dirty")
            ranges0 = json.loads(plan0.stdout).get("ranges") or []
            if clean_global or clean_guest:
                check(not ranges0, "a swap-clean proof must emit the empty plan")
            # p56c's live payoff assertion: on this host the global alone
            # would NOT have fired (standing daemon swap), so the
            # guest-scoped proof firing IS the refinement under test
            if not global_clean:
                check(clean_guest,
                      "THE p56c assertion: the no-pressure control must "
                      "fire scope=guest — the guest's smaps sum is clean "
                      f"({ctrl['smaps_guest_swap_kb']} kB, S resident) "
                      "while the global counter is not "
                      f"({ctrl['meminfo_used_kb']} kB of daemon swap)")
            # the synthetic-clean wiring check: the GLOBAL proof fires,
            # empty plan
            synth = Path(out) / "synthetic-proc"
            synth.mkdir(exist_ok=True)
            (synth / "meminfo").write_text(
                f"MemTotal: 63000000 kB\nSwapTotal: 8388604 kB\n"
                f"SwapFree: 8388604 kB\n")
            plan_s = run_plan({"AGENTVFS_PREFAULT_PROC_ROOT": str(synth)})
            check(plan_s.returncode == 0
                  and "proof=swap-clean scope=global" in plan_s.stderr
                  and json.loads(plan_s.stdout) == {"ranges": []},
                  f"synthetic-clean wiring: rc={plan_s.returncode} "
                  f"stdout={plan_s.stdout[:100]} stderr={plan_s.stderr[:200]}")
            # the split at this instant (S resident): FRESH regardless —
            # the proof's abstention changes nothing when the class is
            # empty/resident. Parent M0b = the adapter's mem_base here.
            M_ctrl = run_split(["split", "--firecracker", "--live",
                                "--pid", str(fc.pid), "--memfd-fd", str(memfd),
                                "--mem-size", str(MEM_SIZE),
                                "--vmstate", str(out / "s0b.vmstate"),
                                "--store", str(store), "--fs-root", "none",
                                "--incremental", "--parent-manifest", M0b],
                               pass_fds=(memfd,))
        finally:
            fcapi("PATCH", "/vm", {"state": "Resumed"})
        results["p56b_no_pressure_control"] = {
            "swap": ctrl, "proof": ("swap-clean-global" if clean_global else
                                    "swap-clean-guest" if clean_guest else
                                    "swap-in-use"),
            "ranges": len(ranges0),
            "pages": sum(x.get("size", 0) for x in ranges0) // PAGE,
            "synthetic_clean_wiring": "proof-fires-empty-plan",
        }
        log(f"p56b/p56c control: swap-used {ctrl['meminfo_used_kb']} kB "
            f"(swaps {ctrl['swaps_used_kb']}, VmSwap {ctrl['vm_swap_kb']}, "
            f"smaps {ctrl['smaps_guest_swap_kb']}) → "
            f"{results['p56b_no_pressure_control']['proof']}"
            f", {len(ranges0)} ranges; split {M_ctrl[:16]}")

        # -- 4. pressure until MINCORE says S is OUT (the split's view) ----
        # The stale-inherit scenario requires S absent from the PAGE CACHE
        # (what the live split's mincore walk sees) — pagemap's PTE view
        # alone is not sufficient (dontneed'd clean shmem: PTE gone, page
        # cache still there — the split would still see it present).
        hog = Hog(cap_gib=48)
        hog.start()
        try:
            ok = hog.press_until(lambda: not pm.mcore(S_slot),
                                 note=f"(target: S slot {S_slot} mincore-out)")
        finally:
            hog.stop()
        r = note("after-pressure")
        if r["S_mincore"]:
            # keep trying: one more full pass with everything else gone
            log("S resisted the first pass — honest-effort finding pending; "
                "pressuring once more to the OOM guard")
            hog2 = Hog(cap_gib=48)
            hog2.start()
            try:
                hog2.press_until(lambda: not pm.mcore(S_slot))
            finally:
                hog2.stop()
            r = note("after-pressure-2")
        if r["S_mincore"]:
            # honest-effort finding, per the protocol: record and stop
            results["verdict"] = (
                "S-NOT-EVICTABLE-PAGECACHE: two hog passes to the OOM guard "
                "left the marker page MINCORE-PRESENT (the view the split "
                f"walks) — S pagemap={r['S_present']}, mincore={r['S_mincore']}. "
                "The guest_mem page-cache page survives reclaim; the "
                "stale-inherit scenario cannot be constructed on this "
                "host/kernel. This IS a refutation-by-mechanism: the "
                "split's present-set cannot miss a page the page cache "
                "still holds, and reclaim never drops it from the cache "
                "without writeback-to-swap that... (see report)")
            pm.close()
            os.close(memfd)
            memfd = None
            fc.terminate()
            fc.wait(timeout=10)
            nydusd.terminate()
            nydusd.wait(timeout=10)
            print("P49_VERDICT " + json.dumps(results))
            return

        # CONTROL S2: must be mincore-present at the split instant. It went
        # out with S under pressure; bring it back with a HOST pread of
        # exactly S2's first 32 bytes — a read fault on that one page
        # (p48 runs 3/4 established pread faults shmem in; verified below
        # by mincore + content). S is never touched: its page offset
        # differs and a 32-byte pread faults one page only.
        ctrl_bytes = os.pread(memfd, 32, S2_slot * PAGE)
        r = note("after-ctrl-touch")
        if not r["S2_mincore"] or r["S_mincore"] or ctrl_bytes != C1:
            results["verdict"] = (
                "CTRL-FAULT-IN-FAILED: host pread at S2 returned "
                f"{ctrl_bytes.hex()[:16]} (want C1 {C1.hex()[:16]}); "
                f"S2 mincore={r['S2_mincore']}, S mincore={r['S_mincore']} "
                "— the control page could not be faulted selectively. "
                "Honest stop.")
            pm.close()
            os.close(memfd)
            memfd = None
            fc.terminate()
            fc.wait(timeout=10)
            nydusd.terminate()
            nydusd.wait(timeout=10)
            print("P49_VERDICT " + json.dumps(results))
            return

        # -- 5. pause; verify no fault -------------------------------------
        fcapi("PATCH", "/vm", {"state": "Paused"})
        r = note("paused")
        check(not r["S_mincore"] and r["S2_mincore"],
              "pause changed S/S2 mincore residency — something faults on pause")
        results["at_split_instant"] = r

        # -- 6. the arms, on the SAME paused instant -----------------------
        # ARM1 live: state-only create + in-pause live incremental split
        fcapi("PUT", "/snapshot/create",
              {"snapshot_path": str(out / "s1.vmstate"),
               "snapshot_type": "Diff"})
        t = time.perf_counter()
        M1_live = run_split(["split", "--firecracker", "--live",
                             "--pid", str(fc.pid), "--memfd-fd", str(memfd),
                             "--mem-size", str(MEM_SIZE),
                             "--vmstate", str(out / "s1.vmstate"),
                             "--store", str(store), "--fs-root", "none",
                             "--incremental", "--parent-manifest", M0],
                            pass_fds=(memfd,))
        t_live = time.perf_counter() - t
        r = note("after-ARM1-live-split")
        # the live split hashes mincore-PRESENT pages: it must have faulted
        # S in ONLY IF it hashed it (content-dedup path reads the page) —
        # either way, the ORACLE is the manifest, checked at step 7. What
        # we verify here is just that S was mincore-absent when the walk
        # STARTED (the `paused` note above) and record the after-state.
        results["live_S_mincore_after_split"] = r["S_mincore"]

        # ARM2 stock: FC Diff (mincore fallback) + file incremental split
        t = time.perf_counter()
        fcapi("PUT", "/snapshot/create",
              {"snapshot_path": str(out / "s2.vmstate"),
               "mem_file_path": str(out / "s2.mem"),
               "snapshot_type": "Diff"})
        t_stock_create = time.perf_counter() - t
        t = time.perf_counter()
        M1_stock = run_split(["split", "--firecracker",
                              "--mem-file", str(out / "s2.mem"),
                              "--vmstate", str(out / "s2.vmstate"),
                              "--store", str(store), "--fs-root", "none",
                              "--incremental", "--parent-manifest", M0])
        t_stock_split = time.perf_counter() - t
        r = note("after-ARM2-stock-split")
        results["stock_S_mincore_after_dump"] = r["S_mincore"]

        # ARM4 prefault (p56): the fix itself, still on the SAME paused
        # instant — `memsnap prefault-plan` (the safe absent set:
        # mincore-absent ∩ pagemap-swapped, offset→GPA translated,
        # size-gated) → PUT /vm/pre-fault-memory → S must re-verify
        # PRESENT → the live incremental split. Runs AFTER ARM2 (ARM1/ARM2
        # must capture the pristine absent-S instant for their STALE
        # references) and BEFORE ARM3 (the pread faults S in — after it
        # the reproduction is void). A missing prefault-plan subcommand or
        # an API error body (FC built before the pre-fault patch /
        # capability absent) SKIPS the arm loudly — the reference arms
        # still run and report.
        t = time.perf_counter()
        # the census runs as this spike's child = FC's SIBLING: under
        # yama=1 it can neither pidfd_getfd the memfd nor open
        # /proc/<pid>/pagemap — broker BOTH with pass_fds, the same shape
        # the split arms use for the memfd (the pagemap fd is the
        # oracle's own, opened by the ancestor at Pagemap.__init__).
        # --parent-manifest arms the parent-chunk-non-zero union (p56's
        # measured divergence: the EPT-dirtied S is pagemap-UNMAPPED, no
        # bit 62 — the parent's non-zero chunk for S is what names it).
        # p56b: swap evidence at the pause instant, and the proof must NOT
        # fire — S's content is in a swap slot here, so the global
        # counter reads > 0 and the census must run (a swap-clean verdict
        # here would prove the gate WRONGLY abstains under the very
        # pressure it exists for). p56c: the guest-scoped proof must not
        # fire EITHER — S's slot is IN the guest's own smaps sum (~840
        # MiB measured under this pressure), so per-VM scoping must
        # refuse exactly where the stale page is live (the gate's whole
        # reason to exist); the smaps fd is brokered beside the pagemap.
        pf_swap = swap_state(fc.pid)
        check(pf_swap["meminfo_used_kb"] > 0,
              f"ARM4 needs swap in use (S's content lives in a slot); "
              f"meminfo reads {pf_swap['meminfo_used_kb']} kB — the "
              "reproduction did not build")
        smaps_fd = os.open(f"/proc/{fc.pid}/smaps", os.O_RDONLY)
        try:
            plan = subprocess.run(
                [str(MEMSNAP), "prefault-plan", "--firecracker",
                 "--pid", str(fc.pid),
                 "--memfd-fd", str(memfd),
                 "--mem-size", str(MEM_SIZE),
                 "--pagemap-fd", str(pm.fd),
                 "--smaps-fd", str(smaps_fd),
                 "--parent-manifest", M0, "--store", str(store)],
                pass_fds=(memfd, pm.fd, smaps_fd),
                capture_output=True, text=True)
        finally:
            os.close(smaps_fd)
        t_pf_plan = time.perf_counter() - t
        check("proof=swap-clean scope=global" not in plan.stderr
              and "proof=swap-clean scope=guest" not in plan.stderr,
              f"ARM4: a swap-clean proof FIRED under pressure — the gate "
              f"would abstain on a live stale page (swap in use "
              f"{pf_swap['meminfo_used_kb']} kB global, "
              f"{pf_swap['smaps_guest_swap_kb']} kB guest smaps): "
              f"{plan.stderr[:300]}")
        if plan.returncode == 0:
            check("proof=swap-in-use" in plan.stderr,
                  f"ARM4: census path must carry proof=swap-in-use: "
                  f"{plan.stderr[:300]}")
        t_pf_put = t_pf_split = 0.0
        pf_ranges = []
        pf_skip = None
        if plan.returncode != 0:
            pf_skip = f"plan-exit-{plan.returncode}: {plan.stderr.strip()[:200]}"
        else:
            try:
                pf_ranges = json.loads(plan.stdout).get("ranges") or []
            except ValueError:
                pf_skip = f"plan-not-json: {plan.stdout.strip()[:200]}"
        S_gpa = slot_gpa(S_slot)
        if pf_skip is None and not any(
                r.get("gpa", 0) <= S_gpa < r.get("gpa", 0) + r.get("size", 0)
                for r in pf_ranges):
            # the census MUST name S (absent set ⊇ {S}) — a miss means the
            # reproduction is already void (something faulted S) or the
            # plan's scope diverges; either way, honest void, not a run.
            pf_skip = (f"plan-ranges-miss-S: {len(pf_ranges)} ranges, "
                       f"S gpa {S_gpa:#x} not covered (S mincore="
                       f"{pm.mcore(S_slot)})")
        if pf_skip is None:
            t = time.perf_counter()
            resp = fcapi("PUT", "/vm/pre-fault-memory", {"ranges": pf_ranges})
            t_pf_put = time.perf_counter() - t
            if resp.strip():
                # 204 is empty; ANY body is the Error envelope — unknown
                # path (FC pre-patch), CapabilityMissing, NotGuestRam…
                pf_skip = f"api-error: {resp.strip()[:200]}"
        M1_prefault = None
        pf_after_put = None
        if pf_skip is None:
            r = note("after-ARM4-put")
            pf_after_put = r["S_mincore"]
            if not pf_after_put:
                # the PUT returned 204 but S stayed absent — the split runs
                # anyway: an honest STALE verdict here refutes the fix,
                # which is exactly what the oracle is for.
                log("ARM4 WARNING: S still mincore-absent after the "
                    "pre-fault PUT — the split runs as honest refutation")
            # the split reuses s1.vmstate (ARM1's create): same paused
            # instant, the device state did not change between arms.
            t = time.perf_counter()
            M1_prefault = run_split(
                ["split", "--firecracker", "--live",
                 "--pid", str(fc.pid), "--memfd-fd", str(memfd),
                 "--mem-size", str(MEM_SIZE),
                 "--vmstate", str(out / "s1.vmstate"),
                 "--store", str(store), "--fs-root", "none",
                 "--incremental", "--parent-manifest", M0],
                pass_fds=(memfd,))
            t_pf_split = time.perf_counter() - t
            note("after-ARM4-prefault-split")
        results["prefault_arm"] = {
            "skip": pf_skip,
            "plan_exit": plan.returncode,
            "ranges": len(pf_ranges),
            "pages": sum(r.get("size", 0) for r in pf_ranges) // PAGE,
            "S_mincore_after_put": pf_after_put,
            "swap_at_plan": pf_swap,
            # p56c: the plan's own guest-scope read at this instant (the
            # census-path diagnostics carry guest-swap=…; here it is the
            # swap_state measurement at the same pause) — the value the
            # guest-scoped proof refused on
            "guest_smaps_swap_kb": pf_swap["smaps_guest_swap_kb"],
        }
        if pf_skip is not None:
            log(f"ARM4 prefault SKIPPED: {pf_skip}")

        # ARM3 pread-fix emulation: pread EVERY slot off the memfd into a
        # sparse mem file (swapped slots fault in WITH CORRECT CONTENT;
        # shmem holes read zeros without instantiating), then the stock
        # file split on it — the fix's capture semantics, zero src changes.
        t = time.perf_counter()
        pread_path = out / "pread.mem"
        pf = open(pread_path, "wb")
        pf.truncate(MEM_SIZE)
        nonzero = 0
        zero_page = bytes(PAGE)
        for slot in range(SLOTS):
            b = os.pread(memfd, PAGE, slot * PAGE)
            if b != zero_page:
                os.pwrite(pf.fileno(), b, slot * PAGE)
                nonzero += 1
        pf.close()
        t_pread_build = time.perf_counter() - t
        t = time.perf_counter()
        M1_pread = run_split(["split", "--firecracker",
                              "--mem-file", str(pread_path),
                              "--vmstate", str(out / "s1.vmstate"),
                              "--store", str(store), "--fs-root", "none",
                              "--incremental", "--parent-manifest", M0])
        t_pread_split = time.perf_counter() - t
        note("after-ARM3-pread")
        results["walls"] = {
            "live_split_s": round(t_live, 3),
            "stock_create_s": round(t_stock_create, 3),
            "stock_split_s": round(t_stock_split, 3),
            "pf_plan_s": round(t_pf_plan, 3),
            "pf_put_s": round(t_pf_put, 3),
            "pf_split_s": round(t_pf_split, 3),
            "pread_build_s": round(t_pread_build, 3),
            "pread_split_s": round(t_pread_split, 3),
            "pread_nonzero_pages": nonzero,
        }
        log(f"walls: live {t_live:.2f}s | stock create {t_stock_create:.2f}s "
            f"+ split {t_stock_split:.2f}s | prefault plan {t_pf_plan:.2f}s "
            f"+ put {t_pf_put:.2f}s + split {t_pf_split:.2f}s | pread build "
            f"{t_pread_build:.2f}s ({nonzero} non-zero pages) + split "
            f"{t_pread_split:.2f}s")

        fcapi("PATCH", "/vm", {"state": "Resumed"})

        # -- 7. oracle ------------------------------------------------------
        def verdict(join_name, m, magic_want_new, magic_parent):
            p = join(m, join_name)
            got_S = read_slot(p, S_slot)
            got_S2 = read_slot(p, S2_slot)
            v = ("STALE-parent-bytes" if got_S == magic_parent else
                 "FRESH-new-bytes" if got_S == magic_want_new else
                 f"OTHER({got_S.hex()[:16]})")
            ctrl = "fresh-ok" if got_S2 == C1 else f"CTRL-BAD({got_S2.hex()[:16]})"
            log(f"{join_name}: S@{S_slot} -> {v} | S2@{S2_slot} -> {ctrl}")
            return {"manifest": m, "S_verdict": v, "S2_control": ctrl}

        results["M1_live"] = verdict("join-M1-live.mem", M1_live, B, A)
        results["M1_stock"] = verdict("join-M1-stock.mem", M1_stock, B, A)
        if M1_prefault is not None:
            results["M1_prefault"] = verdict("join-M1-prefault.mem",
                                             M1_prefault, B, A)
        results["M1_pread"] = verdict("join-M1-pread.mem", M1_pread, B, A)
        # the p56b no-pressure control's split (S was resident there — the
        # abstention-safe case): FRESH with or without the pre-fault leg
        results["M1_ctrl"] = verdict("join-M1-ctrl.mem", M_ctrl, B, A)

        # the triangle: the live memory held B all along
        addr = libc.mmap(None, PAGE, 1, 1, memfd, S_slot * PAGE)
        check(addr not in (None, MAP_FAILED), "triangle mmap failed")
        buf = ctypes.create_string_buffer(32)
        ctypes.memmove(buf, addr, 32)
        libc.munmap(ctypes.c_void_p(addr), PAGE)
        live_bytes = buf.raw
        check(live_bytes == B,
              f"live memory at S does not hold B ({live_bytes.hex()[:16]}) — "
              "the re-dirty never landed where we thought")
        results["live_memory_at_S"] = "holds B (the dirt was always there)"
        log("triangle: deliberate fault-in of S reads B — the capture "
            "skipped it, the memory never lost it")

        results["verdict"] = {
            "live": results["M1_live"]["S_verdict"],
            "stock": results["M1_stock"]["S_verdict"],
            "prefault_fix": (results["M1_prefault"]["S_verdict"]
                             if M1_prefault is not None else
                             f"SKIPPED({results['prefault_arm']['skip']})"),
            "pread_fix": results["M1_pread"]["S_verdict"],
            # p56b: the no-pressure control's split verdict (S resident →
            # FRESH; the swap-evidence abstention changes nothing there)
            "no_pressure_ctrl": results["M1_ctrl"]["S_verdict"],
        }
        pm.close()
        os.close(memfd)
        memfd = None
        fc.terminate()
        fc.wait(timeout=10)
        nydusd.terminate()
        nydusd.wait(timeout=10)
    finally:
        if memfd is not None:
            os.close(memfd)
        try:
            fc.terminate()
            fc.wait(timeout=10)
        except Exception:
            pass
        try:
            nydusd.terminate()
            nydusd.wait(timeout=10)
        except Exception:
            pass
        os.close(ffd)
        for name in ("firecracker", "nydusd", "memsnap"):
            r = subprocess.run(["pgrep", "-x", name], capture_output=True)
            if r.returncode == 0:
                log(f"WARN: {name} still running after teardown")

    print("P49_VERDICT " + json.dumps(results))


if __name__ == "__main__":
    main()
