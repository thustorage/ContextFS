#!/usr/bin/env python3
"""p46 — LIVE-MEMFD permission probe (spike; the no-file checkpoint path's
Leg 0). Question: can `memsnap split --firecracker --live` read guest RAM
straight out of a live (paused) Firecracker process's `guest_mem` memfd,
eliminating the ~4 GiB Diff mem-file round-trip
(benchmarks/agent-state/adapters_fc.py:_checkpoint)?

Mechanism under test (design facts, pinned in the Firecracker source):
  - With any vhost-user device attached (always, in the agentvfs shape),
    FC backs guest RAM with ONE memfd named `guest_mem`, MAP_SHARED,
    sealed shrink/grow (vstate/memory.rs:create_memfd, memfd_backed;
    resources.rs:allocate_memory_regions picks the memfd branch when
    fs.devices is non-empty). In /proc/<fc-pid>/maps it shows as
    `/memfd:guest_mem (deleted)`.
  - A 4 GiB x86_64 guest = TWO regions (the [3 GiB,4 GiB) MMIO32 hole):
    guest-physical [0,3 GiB) + [4 GiB,5 GiB), carved from the SAME memfd
    at cumulative file offsets 0 and 3 GiB (memory.rs:create's running
    `offset`). The maps file-offset column IS the region's base in the
    manifest's linear page space (slot = offset/4096).
  - Present-set: mincore(2) works only on the caller's own mappings, so
    the live-split process mmaps the memfd READ-ONLY MAP_SHARED at the
    region offsets and runs mincore on ITS OWN mapping — the same
    page-cache residency FC's own Diff fallback consults
    (vstate/vm.rs:mincore_bitmap).

Permission shape (the actual probe): memsnap and FC are SIBLINGS (both
children of the python adapter), and /proc/sys/kernel/yama/ptrace_scope=1
restricts ptrace-mode-attach (pidfd_getfd, /proc/pid/mem) to ANCESTORS.
So the ADAPTER must pidfd_open(fc_pid) + pidfd_getfd(memfd_fd) and pass
the fd down (subprocess pass_fds). Legs:

  A  in-process: memfd_create("guest_mem") + a scaled two-region layout
     + PUNCH_HOLE stretches + seals; mmap RO at region offsets + mincore
     + read gives the known content. No FC needed.
  B  cross-process, no FC: a holder child owns the memfd; the PARENT
     (ancestor, the adapter's role) pidfd_getfd's it and hands it to a
     verifier child (sibling of the holder, memsnap's role) via
     pass_fds; the verifier mmaps/mincores/reads and compares against a
     ground-truth file. A negative control has a SIBLING try
     pidfd_getfd + /proc/<holder>/mem — both must fail (this is WHY the
     adapter must broker).
  C  real VM: boot a 4096 MiB agentvfs-shape FC VM (nydusd virtiofs +
     vhost-user fs device), parse /proc/<fc>/maps for guest_mem regions
     (assert the exact [0,4 GiB) two-region tiling), pause, then from
     the SPAWNING process: pidfd_open + pidfd_getfd the memfd, open
     /proc/<fc>/mem, pass BOTH fds to a verifier child, and compare the
     child's mmap+mincore reads against pread of /proc/<fc>/mem (the
     oracle, opened by the ancestor as required).

Usage: python3 scripts/spike/p46-live-memfd-probe.py [--vm] [--out DIR]
  --vm   also run part C (boots nydusd + Firecracker; host must be
         otherwise idle — no leftover firecracker/nydusd)
Exit 0 iff every attempted part passes; prints P46A_/P46B_/P46C_ marker
lines and one P46_VERDICT line.
"""
import argparse
import ctypes
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

PAGE = 4096

# x86_64 syscall numbers (python's os module has none of these three).
SYS_fallocate = 316
SYS_pidfd_open = 434
SYS_pidfd_getfd = 438

PROT_READ = 1
MAP_SHARED = 1
F_ADD_SEALS = 1033
F_SEAL_SHRINK = 2
F_SEAL_GROW = 4
F_SEAL_SEAL = 8
FALLOC_FL_PUNCH_HOLE = 2
FALLOC_FL_KEEP_SIZE = 1

libc = ctypes.CDLL(None, use_errno=True)
libc.syscall.restype = ctypes.c_long
libc.mmap.restype = ctypes.c_void_p
libc.mmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int,
                      ctypes.c_int, ctypes.c_int, ctypes.c_ssize_t]
libc.fallocate.restype = ctypes.c_int
libc.fallocate.argtypes = [ctypes.c_int, ctypes.c_int,
                           ctypes.c_longlong, ctypes.c_longlong]
libc.mincore.argtypes = [ctypes.c_void_p, ctypes.c_size_t,
                         ctypes.POINTER(ctypes.c_ubyte)]
MAP_FAILED = ctypes.c_void_p(-1).value


def log(msg):
    print(f"[p46 {time.strftime('%H:%M:%S')}] {msg}", flush=True)


def check(cond, msg):
    if not cond:
        raise AssertionError(msg)


def syscall(nr, *args):
    """Raw syscall via ctypes; raises OSError with the real errno. Every
    arg is widened to c_long — ctypes varargs default ints to 32 bits, which
    truncates the 64-bit off_t/len args of e.g. fallocate."""
    r = libc.syscall(ctypes.c_long(nr), *(ctypes.c_long(a) for a in args))
    if r < 0:
        e = ctypes.get_errno()
        raise OSError(e, os.strerror(e), f"syscall({nr})")
    return int(r)


def punch_hole(fd, off, length):
    # glibc's fallocate wrapper (the raw SYS_fallocate number is not stable
    # here; the wrapper resolves it). mode = PUNCH_HOLE|KEEP_SIZE.
    if libc.fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE,
                      off, length) != 0:
        e = ctypes.get_errno()
        raise OSError(e, os.strerror(e), "fallocate(PUNCH_HOLE)")


def seal_like_fc(fd):
    """FC's create_memfd seal set: shrink+grow, then seal-the-seals."""
    libc.fcntl(fd, F_ADD_SEALS, F_SEAL_SHRINK | F_SEAL_GROW)
    libc.fcntl(fd, F_ADD_SEALS, F_SEAL_SEAL)


def pidfd_open(pid):
    return syscall(SYS_pidfd_open, pid, 0)


def pidfd_getfd(pidfd, targetfd):
    return syscall(SYS_pidfd_getfd, pidfd, targetfd, 0)


def mmap_ro(fd, offset, length):
    addr = libc.mmap(None, length, PROT_READ, MAP_SHARED, fd, offset)
    if addr in (None, MAP_FAILED):
        raise OSError(ctypes.get_errno(), "mmap failed")
    return addr


def munmap(addr, length):
    libc.munmap(ctypes.c_void_p(addr), length)


def mincore_present(addr, length):
    """Per-page residency of OUR OWN mapping (mincore's one caller rule)."""
    n = length // PAGE
    vec = (ctypes.c_ubyte * n)()
    r = libc.mincore(ctypes.c_void_p(addr), length, vec)
    if r != 0:
        raise OSError(ctypes.get_errno(), "mincore failed")
    return bytes(vec)


def read_mapping(addr, off, n):
    buf = ctypes.create_string_buffer(n)
    ctypes.memmove(buf, addr + off, n)
    return buf.raw


def parse_guest_mem_maps(maps_text, mem_size):
    """The tiling rule: all `/memfd:guest_mem (deleted)` maps lines, sorted
    by file offset, must tile [0, mem_size) EXACTLY — one memfd, cumulative
    region offsets, nothing missing and nothing extra. Returns
    [(vma_start, vma_len, file_off)] plus the shared inode."""
    lines = []
    for line in maps_text.splitlines():
        cols = line.split(None, 5)
        if len(cols) < 6 or cols[5] != "/memfd:guest_mem (deleted)":
            continue
        start, end = (int(x, 16) for x in cols[0].split("-"))
        off = int(cols[2], 16)
        dev, ino = cols[3], int(cols[4])
        lines.append((start, end - start, off, dev, ino))
    if not lines:
        raise AssertionError("no guest_mem mappings found in maps")
    check(len({l[3] for l in lines}) == 1 and len({l[4] for l in lines}) == 1,
          f"guest_mem lines span multiple inodes: {lines}")
    lines.sort(key=lambda l: l[2])
    want = 0
    for (start, length, off, _dev, _ino) in lines:
        check(off == want, f"guest_mem region at file offset {off:#x}, "
              f"expected {want:#x} (tiling broken)")
        check(off % PAGE == 0 and length % PAGE == 0,
              f"guest_mem region [{off:#x},+{length:#x}) not page-aligned")
        want += length
    check(want == mem_size,
          f"guest_mem regions tile {want:#x} bytes, expected {mem_size:#x}")
    return [(l[0], l[1], l[2]) for l in lines], lines[0][4]


# -- part A: in-process memfd, scaled two-region layout ------------------------

def part_a():
    """16 MiB stand-in for a 4 GiB guest: region 0 = [0,12 MiB) at memfd
    offset 0, region 1 = [4 MiB] at cumulative offset 12 MiB (the scaled
    MMIO32-hole shape). Known pages written, some punched back out."""
    reg0_len, reg1_len = 12 * 1024 * 1024, 4 * 1024 * 1024
    mem = reg0_len + reg1_len
    # (region, page-in-region, fill); the punched pages below become holes.
    writes = [(0, 0, 0x11), (0, 1, 0x22), (0, 500, 0x33), (0, 2999, 0x44),
              (1, 0, 0x55), (1, 1, 0x66), (1, 1023, 0x77)]
    punched = {(0, 1), (1, 1)}
    fd = os.memfd_create("guest_mem", 0)
    os.ftruncate(fd, mem)
    for region, page, fill in writes:
        off = (reg0_len if region else 0) + page * PAGE
        os.pwrite(fd, bytes([fill]) * PAGE, off)
    for region, page in punched:
        punch_hole(fd, (reg0_len if region else 0) + page * PAGE, PAGE)
    seal_like_fc(fd)
    regions = [(0, reg0_len), (reg0_len, reg1_len)]

    addr0 = mmap_ro(fd, 0, reg0_len)
    addr1 = mmap_ro(fd, reg0_len, reg1_len)
    try:
        v0, v1 = mincore_present(addr0, reg0_len), mincore_present(addr1, reg1_len)
        for region, addr, vec in [(0, addr0, v0), (1, addr1, v1)]:
            for page, fill in [(p, f) for (r, p, f) in writes if r == region]:
                present = vec[page] & 1
                if (region, page) in punched:
                    check(not present,
                          f"punched page r{region}p{page} still resident")
                    continue
                check(present, f"written page r{region}p{page} not resident")
                got = read_mapping(addr, page * PAGE, PAGE)
                check(got == bytes([fill]) * PAGE,
                      f"r{region}p{page} content {got[:4].hex()} != {fill:02x}*")
        holes0 = sum(1 for b in v0 if not b & 1)
        holes1 = sum(1 for b in v1 if not b & 1)
        # a hole in shmem reads as zero (checked AFTER the mincore pass —
        # reads can materialize pages and would contaminate the residency set)
        check(read_mapping(addr0, 2 * PAGE, 16) == b"\0" * 16,
              "hole read is not zero")
        log(f"P46A_PASS memfd+seals+mmapRO+mincore+read: "
            f"r0 present={reg0_len//PAGE - holes0}/{reg0_len//PAGE} "
            f"r1 present={reg1_len//PAGE - holes1}/{reg1_len//PAGE}, "
            "punched pages absent, written pages byte-exact")
    finally:
        munmap(addr1, reg1_len)
        munmap(addr0, reg0_len)
        os.close(fd)


# -- part B: ancestor pidfd_getfd + sibling verifier (the adapter's shape) ----

HOLDER_MEM = 8 * 1024 * 1024
HOLDER_WRITES = [(0, b"B"), (2047, b"D")]


def holder_main():
    """Internal: create the memfd, write known pages, report the fd number,
    hold it open until killed."""
    fd = os.memfd_create("guest_mem", 0)
    os.ftruncate(fd, HOLDER_MEM)
    for page, fill in HOLDER_WRITES:
        os.pwrite(fd, fill * PAGE, page * PAGE)
    print(fd, flush=True)
    while True:
        time.sleep(60)


def sibling_probe_main(holder_pid, fdno):
    """Internal: the negative control — a SIBLING (memsnap's raw position)
    trying to reach the holder's memfd. Both routes must fail under yama=1."""
    outcomes = {}
    try:
        pidfd = pidfd_open(holder_pid)
        pidfd_getfd(pidfd, fdno)
        outcomes["pidfd_getfd"] = "UNEXPECTEDLY-SUCCEEDED"
    except OSError as e:
        outcomes["pidfd_getfd"] = f"{e.errno}({os.strerror(e.errno)})"
    try:
        fd = os.open(f"/proc/{holder_pid}/mem", os.O_RDONLY)
        os.close(fd)
        outcomes["proc_mem_open"] = "UNEXPECTEDLY-SUCCEEDED"
    except OSError as e:
        outcomes["proc_mem_open"] = f"{e.errno}({os.strerror(e.errno)})"
    print(json.dumps(outcomes), flush=True)


def verifier_main(memfd_fd, oracle_fd, regions_json):
    """Internal: mmap+mincore+read the memfd, comparing every PRESENT page
    against os.pread of the oracle fd (part C: /proc/<fc>/mem, addressed by
    the target's virtual addresses; part B: a ground-truth file at the same
    offsets). Absent pages are never read — a read could materialize them
    and contaminate the residency set."""
    regions = json.loads(regions_json)
    stats, mismatches = [], []
    for file_off, length, vbase in regions:
        addr = mmap_ro(memfd_fd, file_off, length)
        try:
            vec = mincore_present(addr, length)
            present = [i for i, b in enumerate(vec) if b & 1]
            for i in present:
                got = read_mapping(addr, i * PAGE, PAGE)
                want = os.pread(oracle_fd, PAGE, vbase + i * PAGE)
                if got != want:
                    mismatches.append([file_off, i])
            stats.append([file_off, len(present), len(vec)])
        finally:
            munmap(addr, length)
    print(json.dumps({"stats": stats, "mismatches": mismatches}), flush=True)


def part_b():
    here = Path(__file__).resolve()
    holder = subprocess.Popen([sys.executable, str(here), "--holder"],
                              stdout=subprocess.PIPE)
    try:
        fdno = int(holder.stdout.readline().decode().strip())
        time.sleep(0.2)

        # ground truth the verifier compares against (built from the known
        # writes — the parent must NOT read the memfd itself: reads can
        # materialize hole pages and contaminate the residency set)
        truth = tempfile.NamedTemporaryFile(delete=False)
        os.ftruncate(truth.fileno(), HOLDER_MEM)
        for page, fill in HOLDER_WRITES:
            os.pwrite(truth.fileno(), fill * PAGE, page * PAGE)

        # the ancestor (adapter role) reaches into the child's fd table
        t0 = time.perf_counter()
        pidfd = pidfd_open(holder.pid)
        memfd = pidfd_getfd(pidfd, fdno)
        os.close(pidfd)
        dt_ms = (time.perf_counter() - t0) * 1e3
        check(os.fstat(memfd).st_size == HOLDER_MEM,
              f"brokered fd is not the {HOLDER_MEM:#x}-byte memfd")

        # the sibling verifier (memsnap role) gets the BROKERED fd only
        regions = json.dumps([[0, HOLDER_MEM, 0]])
        ver = subprocess.run([sys.executable, str(here), "--verify",
                              str(memfd), str(truth.fileno()), regions],
                             pass_fds=[memfd, truth.fileno()],
                             capture_output=True, check=True)
        out = json.loads(ver.stdout.decode())
        os.close(memfd)
        check(not out["mismatches"], f"verifier mismatches: {out['mismatches']}")
        file_off, present, pages = out["stats"][0]
        check(present == len(HOLDER_WRITES),
              f"expected {len(HOLDER_WRITES)} present pages, got {present}/{pages}")
        log(f"P46B_PASS ancestor pidfd_open+pidfd_getfd ({dt_ms:.1f} ms), "
            f"pass_fds child mmap+mincore+read: present={present}/{pages}, "
            "content byte-exact vs ground truth")

        # negative control: a SIBLING of the holder must be refused
        neg = subprocess.run([sys.executable, str(here), "--sibling-probe",
                              str(holder.pid), str(fdno)],
                             capture_output=True, check=True)
        outcomes = json.loads(neg.stdout.decode())
        check(outcomes["pidfd_getfd"] != "UNEXPECTEDLY-SUCCEEDED",
              "sibling pidfd_getfd succeeded — yama is NOT restricting?")
        check(outcomes["proc_mem_open"] != "UNEXPECTEDLY-SUCCEEDED",
              "sibling /proc/<pid>/mem open succeeded — yama is NOT restricting?")
        log(f"P46B_PASS sibling (memsnap-alone) refused: "
            f"pidfd_getfd errno {outcomes['pidfd_getfd']}, "
            f"/proc/mem errno {outcomes['proc_mem_open']} "
            "(the adapter MUST broker the fd)")
    finally:
        holder.terminate()
        holder.wait(timeout=10)


# -- part C: a real agentvfs-shape FC VM ---------------------------------------

FC = "thirdparty/firecracker/build/cargo_target/debug/firecracker"
NYDUSD = "target/release/nydusd"
FIX = Path("/mnt/disk/agentstate/fc-fixture")
IID = "fsdig8__pytest-5631"
MEM_SIZE_MIB = 4096
MEM_SIZE = MEM_SIZE_MIB * 1024 * 1024


def part_c(out_dir):
    here = Path(__file__).resolve()
    root = here.parent.parent.parent
    fc_bin = root / FC
    nydusd_bin = root / NYDUSD
    for b in (fc_bin, nydusd_bin):
        check(b.is_file(), f"missing {b}")
    for f in (FIX / IID / "boot.rafs", FIX / "vmlinuz-dax",
              FIX / "irfs-block-overlay"):
        check(f.exists(), f"missing fixture {f}")
    for name in ("firecracker", "nydusd"):
        r = subprocess.run(["pgrep", "-x", name], capture_output=True)
        check(r.returncode != 0, f"leftover {name} processes — kill them first")

    out = Path(out_dir)
    shutil.rmtree(out, ignore_errors=True)
    out.mkdir(parents=True)

    # nydusd with an agentvfs store (the p42 shape, minus the block arm)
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
        [str(nydusd_bin), "virtiofs", "--sock", str(out / "vhost.sock"),
         "--rlimit-nofile", "0", "--apisock", str(out / "api.sock"),
         "--log-file", str(out / "nydusd.log"), "--config", str(out / "cfg.json"),
         "--bootstrap", str(FIX / IID / "boot.rafs")],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        for _ in range(150):
            if (out / "api.sock").exists():
                break
            time.sleep(0.2)
        check((out / "api.sock").exists(),
              f"nydusd api socket never appeared:\n{tail(out / 'nydusd.log')}")

        # minimal guest: busybox init that mounts the basics and parks
        irfs = out / "irfs-p46"
        shutil.copytree(FIX / "irfs-block-overlay", irfs)
        (irfs / "init").write_text(
            "#!/bin/busybox sh\n"
            "/bin/busybox --install -s /bin\n"
            "mkdir -p /proc /sys /dev /shm\n"
            "mount -t proc proc /proc\n"
            "mount -t sysfs sysfs /sys\n"
            "mount -t devtmpfs devtmpfs /dev\n"
            "mount -t tmpfs tmpfs /shm\n"
            # dirty a spread of guest pages so the residency set is mixed
            "i=0; while [ $i -lt 4096 ]; do dd if=/dev/urandom of=/shm/w$i "
            "bs=4096 count=1 status=none 2>/dev/null; i=$((i+16)); done\n"
            "sync\n"
            "echo P46_READY\n"
            "exec sh -c 'while :; do sleep 3600; done'\n")
        (irfs / "init").chmod(0o755)
        with open(out / "irfs-p46.cpio.gz", "wb") as f:
            subprocess.run(["sh", "-c",
                           f"cd {irfs} && find . | cpio -o -H newc --quiet | gzip"],
                           stdout=f, check=True)

        guest_log = open(out / "guest.log", "wb")
        fc_log = open(out / "fc.log", "wb")
        fc = subprocess.Popen(
            [str(fc_bin), "--api-sock", str(out / "fc.sock"),
             "--id", f"p46-{os.getpid()}"],
            stdin=subprocess.DEVNULL, stdout=guest_log, stderr=fc_log,
            cwd=out)
        try:
            for _ in range(100):
                if (out / "fc.sock").exists():
                    break
                time.sleep(0.1)
            check((out / "fc.sock").exists(),
                  f"FC api socket never appeared:\n{tail(out / 'fc.log')}")

            def fcapi(method, path, body=None):
                cmd = ["curl", "-sS", "--unix-socket", str(out / "fc.sock"),
                       "-X", method, "-H", "Content-Type: application/json"]
                if body is not None:
                    cmd += ["--data-raw", json.dumps(body)]
                cmd += [f"http://localhost{path}"]
                r = subprocess.run(cmd, capture_output=True, text=True)
                check(r.returncode == 0, f"fc api {method} {path}: {r.stderr}")
                return r.stdout

            fcapi("PUT", "/machine-config",
                  {"vcpu_count": 2, "mem_size_mib": MEM_SIZE_MIB})
            fcapi("PUT", "/boot-source", {
                "kernel_image_path": str(FIX / "vmlinuz-dax"),
                "initrd_path": str(out / "irfs-p46.cpio.gz"),
                "boot_args": "console=ttyS0 reboot=k panic=1 quiet loglevel=3"})
            fcapi("PUT", "/fs/agentvfs",
                  {"fs_id": "agentvfs", "socket": str(out / "vhost.sock"),
                   "tag": "agentvfs"})
            fcapi("PUT", "/actions", {"action_type": "InstanceStart"})

            t0 = time.time()
            while time.time() - t0 < 180:
                g = (out / "guest.log").read_bytes()
                if b"P46_READY" in g:
                    break
                if b"Kernel panic" in g:
                    raise AssertionError(f"guest panicked:\n{tail_text(g)}")
                check(fc.poll() is None, f"FC died early:\n{tail(out / 'fc.log')}")
                time.sleep(0.2)
            check(b"P46_READY" in (out / "guest.log").read_bytes(),
                  f"guest never became ready:\n"
                  f"{tail_text((out / 'guest.log').read_bytes())}")
            time.sleep(2)  # a little more guest dirt

            maps = Path(f"/proc/{fc.pid}/maps").read_text()
            regions, ino = parse_guest_mem_maps(maps, MEM_SIZE)
            r0, r1 = regions
            check(r0[2] == 0 and r0[1] == 3 * 1024**3,
                  f"region 0 not [0,3 GiB) @off 0: {r0}")
            check(r1[2] == 3 * 1024**3 and r1[1] == 1024**3,
                  f"region 1 not [+1 GiB) @off 3 GiB: {r1}")
            log(f"P46C_PASS maps parse: 2 guest_mem regions tile [0,4 GiB) "
                f"exactly (inode {ino}); the MMIO32-hole two-region shape "
                "confirmed on a live VM")

            # find the memfd's fd number inside FC
            fdno = None
            for ent in os.listdir(f"/proc/{fc.pid}/fd"):
                try:
                    link = os.readlink(f"/proc/{fc.pid}/fd/{ent}")
                except OSError:
                    continue
                if link == "/memfd:guest_mem (deleted)":
                    fdno = int(ent)
                    break
            check(fdno is not None, "no /memfd:guest_mem fd in FC's fd table")

            # freeze the guest so the oracle compare is against one instant
            t_pause = time.perf_counter()
            fcapi("PATCH", "/vm", {"state": "Paused"})
            pause_ms = (time.perf_counter() - t_pause) * 1e3
            try:
                # the SPAWNER (ancestor) does the broker work
                pidfd = pidfd_open(fc.pid)
                memfd = pidfd_getfd(pidfd, fdno)
                os.close(pidfd)
                st = os.fstat(memfd)
                check(st.st_size == MEM_SIZE, f"memfd size {st.st_size:#x}")
                check(st.st_ino == ino,
                      f"memfd inode mismatch: fstat {st.st_ino} vs maps {ino}")
                log(f"P46C_PASS pidfd_open+pidfd_getfd by the spawner: "
                    f"memfd fdno {fdno} duped, size {st.st_size:#x}")

                procmem = os.open(f"/proc/{fc.pid}/mem", os.O_RDONLY)
                try:
                    reg_json = json.dumps(
                        [[off, length, vbase]
                         for (vbase, length, off) in regions])
                    t0 = time.perf_counter()
                    ver = subprocess.run(
                        [sys.executable, str(here), "--verify",
                         str(memfd), str(procmem), reg_json],
                        pass_fds=[memfd, procmem], capture_output=True,
                        check=True)
                    dt_ms = (time.perf_counter() - t0) * 1e3
                    res = json.loads(ver.stdout.decode())
                    check(not res["mismatches"],
                          f"verifier mismatches: {res['mismatches'][:8]}")
                    for [off, present, pages] in res["stats"]:
                        check(0 < present < pages,
                              f"region {off:#x}: present={present}/{pages} "
                              "(need a mixed residency set for a meaningful probe)")
                    log(f"P46C_PASS sibling verifier (pass_fds): "
                        f"stats={res['stats']} vs /proc/<fc>/mem oracle, "
                        f"verifier wall {dt_ms:.0f} ms — every mincore-present "
                        "page byte-identical")
                finally:
                    os.close(procmem)
                os.close(memfd)
            finally:
                fcapi("PATCH", "/vm", {"state": "Resumed"})
            log(f"P46C_PASS full flow (pause {pause_ms:.0f} ms): the "
                "ancestor-brokered live memfd read works under "
                f"yama={Path('/proc/sys/kernel/yama/ptrace_scope').read_text().strip()} "
                f"as uid={os.getuid()}")
        finally:
            guest_log.close()
            fc_log.close()
            fc.terminate()
            try:
                fc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                fc.kill()
                fc.wait()
    finally:
        nydusd.terminate()
        try:
            nydusd.wait(timeout=10)
        except subprocess.TimeoutExpired:
            nydusd.kill()
            nydusd.wait()
    for name in ("firecracker", "nydusd"):
        r = subprocess.run(["pgrep", "-x", name], capture_output=True)
        check(r.returncode != 0, f"{name} still running after teardown")


def tail(path, n=30):
    try:
        return "\n".join(Path(path).read_text(errors="replace").splitlines()[-n:])
    except OSError:
        return "(unreadable)"


def tail_text(text, n=30):
    return "\n".join(text.decode(errors="replace").splitlines()[-n:])


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--vm", action="store_true",
                    help="also run part C (boots a real FC VM)")
    ap.add_argument("--out", default="/mnt/disk/agentstate/p46-live-memfd")
    ap.add_argument("--holder", action="store_true", help=argparse.SUPPRESS)
    ap.add_argument("--sibling-probe", nargs=2, help=argparse.SUPPRESS)
    ap.add_argument("--verify", nargs=3, help=argparse.SUPPRESS)
    args = ap.parse_args()

    if args.holder:
        holder_main()
        return
    if args.sibling_probe:
        sibling_probe_main(int(args.sibling_probe[0]), int(args.sibling_probe[1]))
        return
    if args.verify:
        verifier_main(int(args.verify[0]), int(args.verify[1]), args.verify[2])
        return

    results = {}
    for name, fn in [("A", part_a), ("B", part_b)]:
        try:
            fn()
            results[name] = "PASS"
        except Exception as e:  # noqa: BLE001 — a probe reports, not hides
            results[name] = f"FAIL: {e}"
            log(f"P46{name}_FAIL {e}")
    if args.vm:
        try:
            part_c(args.out)
            results["C"] = "PASS"
        except Exception as e:  # noqa: BLE001
            results["C"] = f"FAIL: {e}"
            log(f"P46C_FAIL {e}")
    ok = all(v == "PASS" for v in results.values())
    print("P46_VERDICT " + ("PASS " if ok else "FAIL ")
          + " ".join(f"{k}={v}" for k, v in sorted(results.items())), flush=True)
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
