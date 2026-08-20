#!/usr/bin/env python3
"""p48 — SWAP-PRESSURE PROBE for the live split (p46/p47 §4ae caveat).

The recorded caveat: the `guest_mem` memfd is swappable shmem, so a
swapped-out page is mincore-ABSENT, and BOTH capture paths skip it —
FC's own mincore-Diff fallback (vm.rs:777-781, their TODO names exactly
this hole) AND the live split's mincore walk. An incremental split then
inherits the parent's STALE chunk for that slot: silent memory staleness
on restore. This host: ~60 GB RAM, 8 GB swap, swappiness 60.

Questions, answered in order (any NO on (1) collapses the caveat):
  Q1 can guest_mem pages swap out at all? Boot an agentvfs-shape 4 GiB
     VM, dirty a marker pattern guest-side (dd from the guest serial
     driver shape), then apply host pressure via a hog allocating+touching
     anon memory toward ~55 GB. Measure /proc/<fc>/status VmSwap and
     mincore censuses on the brokered memfd (the p46 machinery).
  Q2 IF swap-out manifests: does a live incremental checkpoint then
     record the STALE parent chunk for a swapped page the guest had
     re-dirtied? Oracle: guest writes marker A at slot X (checkpoint 1 =
     parent), guest re-dirties X to marker B, pressure swaps X out, live
     incremental checkpoint 2, then JOIN the new manifest and read slot
     X's bytes: B = honest, A = STALE. A stock-arm twin (FC Diff file)
     shows whether the hole is shared (expected yes).
  Q3 mitigation A/B: mlock2(0) on the ADAPTER's brokered RO mapping pins
     the shared shmem pages for every mapper (page cache is common).
     Measure (a) VmSwap/census under the same pressure with the mlock
     held, (b) the one-time populate cost (mlock faults every page in).

Pressure method (documented choice): a plain unprivileged hog process —
calloc + touch, stepped up until VmSwap on the FC process is non-zero or
the hog OOMs/aborts. No cgroup-v2 pressure (setting memory.high on the
FC process needs cgroup ownership games outside the spike's scope; the
hog achieves global reclaim honestly, which is also the production
failure mode — a busy host).

Usage: sudo not required. python3 scripts/spike/p48-swap-pressure.py
       [--out DIR] [--skip-stale] [--skip-mlock]
Host must be otherwise idle; no leftover firecracker/nydusd. Everything
spawned is torn down.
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
libc.mincore.argtypes = [ctypes.c_void_p, ctypes.c_size_t,
                         ctypes.POINTER(ctypes.c_ubyte)]
libc.mlock.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
libc.munmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
_U8 = ctypes.c_ubyte
MAP_FAILED = ctypes.c_void_p(-1).value


def log(msg):
    print(f"[p48 {time.strftime('%H:%M:%S')}] {msg}", flush=True)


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
    # flags must be an explicit 0 — ctypes varargs leave missing syscall
    # args garbage (EINVAL here; the p46 probe made the same mistake once)
    return syscall(SYS_pidfd_open, pid, 0)


def pidfd_getfd(pidfd, fd):
    return syscall(SYS_pidfd_getfd, pidfd, fd, 0)


def broker_memfd(fc_pid):
    """The p46 broker: maps tiling + pidfd_getfd of the guest_mem memfd.
    Returns (memfd, regions[(file_off, len, vbase)])."""
    spans = []
    for line in Path(f"/proc/{fc_pid}/maps").read_text().splitlines():
        cols = line.split()
        if len(cols) < 6 or " ".join(cols[5:]) != "/memfd:guest_mem (deleted)":
            continue
        lo, hi = (int(x, 16) for x in cols[0].split("-"))
        spans.append((int(cols[2], 16), hi - lo, int(cols[4]), lo))
    check(spans, "no guest_mem mappings")
    spans.sort()
    tiled = 0
    for off, ln, _ino, _vbase in spans:
        check(off == tiled, f"tiling broken at {off:#x}")
        tiled += ln
    check(tiled == MEM_SIZE, f"tile {tiled:#x} != {MEM_SIZE:#x}")
    fdno = None
    for ent in os.listdir(f"/proc/{fc_pid}/fd"):
        try:
            if os.readlink(f"/proc/{fc_pid}/fd/{ent}") == "/memfd:guest_mem (deleted)":
                fdno = int(ent)
                break
        except OSError:
            continue
    check(fdno is not None, "no guest_mem fd")
    pidfd = pidfd_open(fc_pid)
    try:
        memfd = pidfd_getfd(pidfd, fdno)
    finally:
        os.close(pidfd)
    return memfd, spans


def census(memfd, spans, addr_of=None):
    """mincore census per region; returns {file_off: present_pages}.
    `addr_of` optionally maps an already-held mapping base per region."""
    out = {}
    for off, ln, _ino, _vbase in spans:
        if addr_of is not None and off in addr_of:
            a = addr_of[off]
        else:
            a = libc.mmap(None, ln, 1, 1, memfd, off)
            check(a not in (None, MAP_FAILED), "census mmap failed")
        vec = (_U8 * (ln // PAGE))()
        r = libc.mincore(ctypes.c_void_p(a), ln, vec)
        if addr_of is None or off not in addr_of:
            libc.munmap(ctypes.c_void_p(a), ln)
        check(r == 0, "mincore failed")
        out[off] = sum(1 for b in vec if b & 1)
    return out


def vm_swap_kb(pid):
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        if line.startswith("VmSwap:"):
            return int(line.split()[1])
    return 0


class Hog:
    """Anon-memory pressure: allocate+touch in 1 GiB steps until VmSwap
    on the target rises (or the step fails / a cap is reached)."""
    def __init__(self, target_pid, cap_gib=56):
        self.target_pid = target_pid
        self.cap_gib = cap_gib
        self.proc = None
        self.gib = 0

    def _script(self):
        # child: touch 1 GiB at a time, report each step, hold
        return ("import sys,time\n"
                "buf=b''\n"
                "step=1<<30\n"
                "for g in range(int(sys.argv[1])):\n"
                "    b=bytearray(step)\n"
                "    for i in range(0,step,4096):\n"
                "        b[i]=1\n"
                "    buf+=b\n"
                "    print('HOG',g+1,flush=True)\n"
                "    time.sleep(0.5)\n"
                "print('HOGDONE',flush=True)\n"
                "time.sleep(3600)\n")

    def start(self):
        self.proc = subprocess.Popen(
            [sys.executable, "-c", self._script(), str(self.cap_gib)],
            stdout=subprocess.PIPE, text=True)
        return self.proc

    def press_until_swapped(self, memfd, spans, max_wait_s=240, want_kb=64 * 1024):
        """Step the hog until the FC process's VmSwap >= want_kb."""
        t0 = time.time()
        last = None
        while time.time() - t0 < max_wait_s:
            line = self.proc.stdout.readline()
            if not line:
                break
            line = line.strip()
            if line.startswith("HOG "):
                self.gib = int(line.split()[1])
            sw = vm_swap_kb(self.target_pid)
            c = census(memfd, spans)
            if last is None or (time.time() - last) > 5:
                log(f"hog {self.gib} GiB touched | FC VmSwap {sw} kB | "
                    f"census {c}")
                last = time.time()
            if sw >= want_kb:
                log(f"swap-out manifest: FC VmSwap {sw} kB after "
                    f"{self.gib} GiB of hog pressure")
                return sw, c
        return vm_swap_kb(self.target_pid), census(memfd, spans)

    def stop(self):
        if self.proc and self.proc.poll() is None:
            self.proc.kill()
            self.proc.wait(timeout=10)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", default="/mnt/disk/agentstate/p48-swap")
    ap.add_argument("--skip-stale", action="store_true")
    ap.add_argument("--skip-mlock", action="store_true")
    args = ap.parse_args()

    for name in ("firecracker", "nydusd", "memsnap"):
        r = subprocess.run(["pgrep", "-x", name], capture_output=True)
        check(r.returncode != 0, f"leftover {name} — kill it first")

    out = Path(args.out)
    shutil.rmtree(out, ignore_errors=True)
    out.mkdir(parents=True)
    results = {}

    # ---- boot (FC stdin = the console FIFO, so the guest shell is ours)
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
    # init: exec a shell READING THE CONSOLE (busybox sh < /dev/console):
    # commands arrive on the FIFO (FC stdin), markers print to guest.log
    (irfs / "init").write_text(
        "#!/bin/busybox sh\n"
        "/bin/busybox --install -s /bin\n"
        "mkdir -p /proc /sys /dev /shm\n"
        "mount -t proc proc /proc\n"
        "mount -t sysfs sysfs /sys\n"
        "mount -t devtmpfs devtmpfs /dev\n"
        "mount -t tmpfs tmpfs /shm\n"
        "echo P48_BOOTED\n"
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
        [str(FC), "--api-sock", str(out / "fc.sock"), "--id", f"p48-{os.getpid()}"],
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

    def gcmd(marker, line, timeout=60):
        """Send a command; wait for its RESULT marker. The echoed command
        text contains the marker token itself, so the wait counts marker
        occurrences and needs one MORE than before the write (the echo is
        one, the result line is the second)."""
        g = (out / "guest.log").read_bytes().decode(errors="replace")
        before = g.count(f"{marker}_")
        os.write(ffd, f"{line}; echo {marker}_$?\n".encode())
        t0 = time.time()
        while time.time() - t0 < timeout:
            g = (out / "guest.log").read_bytes().decode(errors="replace")
            if g.count(f"{marker}_") > before + 1:
                # the echoed command line + the shell's result line
                return g
            time.sleep(0.3)
        raise TimeoutError(f"guest never answered {marker}")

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
            if b"P48_BOOTED" in (out / "guest.log").read_bytes():
                break
            time.sleep(0.2)
        check(b"P48_BOOTED" in (out / "guest.log").read_bytes(),
              "guest never booted")
        time.sleep(1)

        # -- Q1: can guest_mem pages swap out under host pressure? ------
        log("Q1: dirtying ~1.5 GiB of guest RAM with a marker pattern")
        gcmd("P48_DIRTY",
             "i=0; while [ $i -lt 48 ]; do dd if=/dev/urandom of=/shm/m$i "
             "bs=1M count=32 status=none; i=$((i+1)); done; sync",
             timeout=240)
        memfd, spans = broker_memfd(fc.pid)
        base = census(memfd, spans)
        sw0 = vm_swap_kb(fc.pid)
        log(f"Q1 baseline: census {base} | FC VmSwap {sw0} kB")
        hog = Hog(fc.pid)
        hog.start()
        try:
            sw1, c1 = hog.press_until_swapped(memfd, spans)
        finally:
            hog.stop()
        c2 = census(memfd, spans)   # after the hog dies (pages may return)
        swapped = sum(base[k] - c1.get(k, 0) for k in base)
        results["Q1"] = {
            "baseline_census": base, "under_pressure_census": c1,
            "after_hog_census": c2, "vm_swap_kb": sw1,
            "baseline_present": sum(base.values()),
            "min_present_under_pressure": min(c1.values()),
            "pages_lost_from_census": swapped,
        }
        log(f"Q1 VERDICT: FC VmSwap {sw1} kB; census lost {swapped} pages "
            f"under pressure (present {sum(base.values())} -> "
            f"{sum(c1.values())})")
        if sw1 == 0 and swapped == 0:
            log("Q1: NO swap-out after honest effort — the caveat does not "
                "manifest on this host/config; recording and stopping.")
            results["verdict"] = "no-swap-out"
            print("P48_VERDICT no-swap-out: " + json.dumps(results["Q1"]))
            return
        if args.skip_stale:
            log("--skip-stale: stopping after Q1")
            results["verdict"] = "swap-out-only"
            print("P48_VERDICT swap-out-only: " + json.dumps(results))
            return

        # -- Q2: staleness oracle ---------------------------------------
        # One 4 KiB marker page at a KNOWN guest tmpfs path, generated
        # GUEST-SIDE (dd urandom — pushing bytes over the serial tty is
        # unreliable: the canonical input queue drops long lines) and its
        # first 32 bytes REPORTED back via od, parsed off guest.log. The
        # oracle is exact: JOIN the parent manifest, locate the marker
        # slot by MAGIC_A content; each child join is read at that exact
        # slot. STALE = the parent's bytes; HONEST = the new ones.
        def marker_write(tag):
            gcmd(f"P48_W{tag}",
                 "dd if=/dev/urandom of=/shm/stale.bin bs=4096 count=1 "
                 "status=none; sync", timeout=60)
            os.write(ffd, f"echo P48_MAGIC{tag}_BEGIN\n".encode())
            os.write(ffd, f"head -c 32 /shm/stale.bin | od -An -tx1 -v\n".encode())
            os.write(ffd, f"echo P48_MAGIC{tag}_END\n".encode())
            t0 = time.time()
            while time.time() - t0 < 30:
                g = (out / "guest.log").read_text(errors="replace")
                m = g.rfind(f"P48_MAGIC{tag}_BEGIN")
                e = g.find(f"P48_MAGIC{tag}_END", m)
                if m >= 0 and e > m:
                    # only the od lines between the markers: strip the
                    # shell prompt/echo line(s) — od -An output is two
                    # hex-byte rows; keep lines that are pure hex bytes
                    rows = []
                    for ln in g[m:e].splitlines()[1:]:
                        toks = ln.replace("~ #", "").split()
                        if toks and all(len(t) == 2 and int(t, 16) >= 0
                                        for t in toks):
                            rows.append("".join(toks))
                    if rows:
                        return bytes.fromhex("".join(rows))
                time.sleep(0.3)
            raise TimeoutError(f"magic {tag} never reported")

        MAGIC_A = marker_write("A")
        log(f"Q2: marker A magic {MAGIC_A.hex()[:24]}…")
        # parent checkpoint (live, full)
        store = out / "memstore"
        store.mkdir(exist_ok=True)
        (store / "version").write_bytes(b"2\n")
        fcapi("PATCH", "/vm", {"state": "Paused"})
        fcapi("PUT", "/snapshot/create",
              {"snapshot_path": str(out / "s1.vmstate"), "snapshot_type": "Diff"})
        r = subprocess.run([str(MEMSNAP), "split", "--firecracker", "--live",
                            "--pid", str(fc.pid), "--memfd-fd", str(memfd),
                            "--mem-size", str(MEM_SIZE),
                            "--vmstate", str(out / "s1.vmstate"),
                            "--store", str(store), "--fs-root", "none"],
                           pass_fds=(memfd,), capture_output=True, text=True)
        check(r.returncode == 0, f"parent split failed: {r.stderr}")
        parent = r.stdout.strip()
        fcapi("PATCH", "/vm", {"state": "Resumed"})
        log(f"Q2 parent manifest {parent[:16]}")

        log("Q2: re-dirtying the marker page to B")
        MAGIC_B = marker_write("B")
        log(f"Q2: marker B magic {MAGIC_B.hex()[:24]}…")
        # pressure again to push the B page out
        hog = Hog(fc.pid)
        hog.start()
        try:
            sw2, _ = hog.press_until_swapped(memfd, spans, want_kb=sw1 or 65536)
        finally:
            hog.stop()
        cb = census(memfd, spans)
        log(f"Q2: under pressure VmSwap {sw2} kB, census {cb}")

        fcapi("PATCH", "/vm", {"state": "Paused"})
        fcapi("PUT", "/snapshot/create",
              {"snapshot_path": str(out / "s2.vmstate"), "snapshot_type": "Diff"})
        r = subprocess.run([str(MEMSNAP), "split", "--firecracker", "--live",
                            "--pid", str(fc.pid), "--memfd-fd", str(memfd),
                            "--mem-size", str(MEM_SIZE),
                            "--vmstate", str(out / "s2.vmstate"),
                            "--store", str(store), "--fs-root", "none",
                            "--incremental", "--parent-manifest", parent],
                           pass_fds=(memfd,), capture_output=True, text=True)
        check(r.returncode == 0, f"incremental split failed: {r.stderr}")
        child = r.stdout.strip()
        # stock-arm twin: FC's own Diff file path on the SAME paused state
        fcapi("PUT", "/snapshot/create",
              {"snapshot_path": str(out / "s2s.vmstate"),
               "mem_file_path": str(out / "s2s.mem"),
               "snapshot_type": "Diff"})
        r2 = subprocess.run([str(MEMSNAP), "split", "--firecracker",
                             "--mem-file", str(out / "s2s.mem"),
                             "--vmstate", str(out / "s2s.vmstate"),
                             "--store", str(store), "--fs-root", "none",
                             "--incremental", "--parent-manifest", parent],
                            capture_output=True, text=True)
        check(r2.returncode == 0, f"stock split failed: {r2.stderr}")
        stock_child = r2.stdout.strip()
        fcapi("PATCH", "/vm", {"state": "Resumed"})

        # oracle: parent join locates the marker slot by content; each
        # child join is read at that exact slot
        def join_read(m, name):
            j = out / name
            subprocess.run([str(MEMSNAP), "join", "--firecracker",
                            "--manifest", m, "--store", str(store),
                            "--out", str(j)], check=True,
                           capture_output=True, text=True)
            with open(j, "rb") as f:
                data = f.read()   # 4 GiB read into RAM is fine (60 GB host)
            return data

        pdata = join_read(parent, "join-parent.mem")
        # the magic exists in guest RAM TWICE: the tmpfs page (page-aligned)
        # and the od-pipeline's pipe buffer (arbitrary offset) — search
        # aligned slots only, and take the first (the file page)
        slot_off = next(
            (o for o in range(0, len(pdata) - 32, PAGE)
             if pdata[o:o + 32] == MAGIC_A), -1)
        check(slot_off >= 0, "parent marker not found at a page-aligned slot")
        results["Q2_marker_slot"] = slot_off // PAGE
        verdicts = {}
        for tag, m in (("live", child), ("stock", stock_child)):
            data = join_read(m, f"join-{tag}.mem")
            got = data[slot_off:slot_off + 32]
            verdicts[tag] = ("STALE-parent-bytes" if got == MAGIC_A else
                             "HONEST-new-bytes" if got == MAGIC_B else
                             f"OTHER({got[:16]!r})")
            results[f"Q2_{tag}"] = {"manifest": m, "verdict": verdicts[tag]}
            log(f"Q2 {tag}: manifest {m[:16]} slot {slot_off//PAGE} -> "
                f"{verdicts[tag]}")
        del pdata
        results["verdict"] = "swap-out+oracle " + json.dumps(verdicts)

        # -- Q3: mlock mitigation (spike evidence only, NOT wired) -------
        # The adapter's brokered RO mapping of the same shmem: mlock(2)
        # (no ONFAULT) pins the pages for EVERY mapper (shared page
        # cache). Measure (a) VmSwap/census under the SAME pressure with
        # the mlock held, (b) the one-time populate cost.
        if not args.skip_mlock:
            log("Q3: mlock the brokered mapping, re-dirty, re-pressurize")
            # map the whole memfd RO once and mlock it (populate cost timed).
            # RLIMIT_MEMLOCK is 8 MiB on this host — a 4 GiB mlock needs
            # root, so the spike locks the largest span that FITS: 6 MiB
            # at region 0's start (1632 pages), verified by census inside
            # the locked span vs the whole file under the same pressure.
            LOCK_SPAN = 6 * 1024 * 1024
            t_m = time.perf_counter()
            base_addr = libc.mmap(None, LOCK_SPAN, 1, 1, memfd, 0)
            check(base_addr not in (None, MAP_FAILED), "Q3 mmap failed")
            ctypes.set_errno(0)
            rc = libc.mlock(ctypes.c_void_p(base_addr), LOCK_SPAN)
            t_mlock = time.perf_counter() - t_m
            check(rc == 0, f"mlock({LOCK_SPAN}) failed: "
                           f"{os.strerror(ctypes.get_errno())} "
                           f"(RLIMIT_MEMLOCK is 8 MiB)")
            log(f"Q3: mlock({LOCK_SPAN>>20} MiB) populate took "
                f"{t_mlock*1e3:.0f} ms")
            gcmd("P48_MK",
                 "for i in $(seq 64); do dd if=/dev/urandom of=/shm/q3_$i "
                 "bs=1M count=16 status=none; done; sync", timeout=180)
            c_pre = census(memfd, spans)
            hog = Hog(fc.pid)
            hog.start()
            try:
                sw3, c3c = hog.press_until_swapped(
                    memfd, spans, want_kb=1, max_wait_s=180)
            finally:
                hog.stop()
            # the locked span is memfd [0, LOCK_SPAN): count present pages
            # inside it vs the whole file under pressure
            vec_lock = (_U8 * (LOCK_SPAN // PAGE))()
            r3 = libc.mincore(ctypes.c_void_p(base_addr), LOCK_SPAN, vec_lock)
            check(r3 == 0, "Q3 mincore on locked span failed")
            lock_present = sum(1 for b in vec_lock if b & 1)
            results["Q3"] = {
                "locked_span_mib": LOCK_SPAN >> 20,
                "mlock_populate_ms": int(t_mlock * 1e3),
                "vm_swap_kb_with_mlock": sw3,
                "census_before": sum(c_pre.values()),
                "census_under_pressure": sum(c3c.values()),
                "locked_span_present_pages": lock_present,
                "locked_span_pages": LOCK_SPAN // PAGE,
            }
            log(f"Q3 VERDICT: with the {LOCK_SPAN>>20} MiB mlock, FC VmSwap "
                f"{sw3} kB; whole-file census {sum(c_pre.values())} -> "
                f"{sum(c3c.values())}, but the LOCKED span holds "
                f"{lock_present}/{LOCK_SPAN//PAGE} pages resident")
            libc.munmap(ctypes.c_void_p(base_addr), LOCK_SPAN)
        else:
            log("Q3 skipped (--skip-mlock)")

        os.close(memfd)
        fc.terminate()
        fc.wait(timeout=10)
        nydusd.terminate()
        nydusd.wait(timeout=10)
        print("P48_VERDICT " + json.dumps(results))
    finally:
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
        os.close(ffd) if ffd else None
        for name in ("firecracker", "nydusd"):
            r = subprocess.run(["pgrep", "-x", name], capture_output=True)
            if r.returncode == 0:
                log(f"WARN: {name} still running after teardown")


if __name__ == "__main__":
    main()
