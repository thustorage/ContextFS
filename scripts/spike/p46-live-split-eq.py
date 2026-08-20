#!/usr/bin/env python3
"""p46 — IN-SITU LIVE-SPLIT EQUIVALENCE driver (spike Leg 1 item 5, the
headline evidence). Boots a quiescent agentvfs-shape FC VM (4 GiB, one
vhost-user fs device → guest RAM is one sealed `guest_mem` memfd), then
at ONE paused instant takes the same memory snapshot two ways:

  LIVE  the spawner (ancestor of both FC and memsnap — the only role
        yama ptrace_scope=1 permits) pidfd_open+pidfd_getfd's FC's
        guest_mem memfd and runs `memsnap split --firecracker --live
        --pid <fc> --memfd-fd <n> --mem-size <bytes>` with the fd passed
        down; present = mincore on the split's own RO mapping. No mem
        file is ever written.
  FILE  the stock path: FC `snapshot/create` (Diff) writes the mem file,
        `memsnap split --firecracker --incremental` reads it back.

The two manifests MUST be byte-identical. Because mincore residency (the
live present-set) ⊇ KVM's dirty bitmap (the Diff present-set), the two
splits are run PARENTLESS (the full form) so both present-sets map to the
same content rule: present → hash, absent → zero chunk. A parent-bearing
comparison is a Leg-2 question (see the risks in the spike report).

Also records both walls. Cleanup: everything spawned is killed and
re-checked.

Usage: OUT=<dir> [MEMSNAP=<path>] python3 scripts/spike/p46-live-split-eq.py
Host must be otherwise idle; no leftover firecracker/nydusd.
"""
import ctypes
import json
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

PAGE = 4096
SYS_pidfd_open = 434
SYS_pidfd_getfd = 438

ROOT = Path(__file__).resolve().parent.parent.parent
FC = ROOT / "thirdparty/firecracker/build/cargo_target/debug/firecracker"
NYDUSD = ROOT / "target/release/nydusd"
MEMSNAP = Path(os.environ.get("MEMSNAP", ROOT / "target/debug/memsnap"))
FIX = Path("/mnt/disk/agentstate/fc-fixture")
IID = "fsdig8__pytest-5631"
MEM_MIB = 4096
MEM_SIZE = MEM_MIB * 1024 * 1024

libc = ctypes.CDLL(None, use_errno=True)
libc.syscall.restype = ctypes.c_long


def log(msg):
    print(f"[p46eq {time.strftime('%H:%M:%S')}] {msg}", flush=True)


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


def parse_guest_mem_maps(maps_text, mem_size):
    """Same tiling rule as src/agentvfs/src/memsnap_fc.rs (probe-side copy
    so the driver stays independent of the code under test)."""
    spans = []
    for line in maps_text.splitlines():
        cols = line.split()
        if len(cols) < 6 or " ".join(cols[5:]) != "/memfd:guest_mem (deleted)":
            continue
        s, e = (int(x, 16) for x in cols[0].split("-"))
        spans.append((int(cols[2], 16), e - s, int(cols[4])))
    check(spans, "no guest_mem mappings")
    check(len({sp[2] for sp in spans}) == 1, "guest_mem spans multiple inodes")
    spans.sort()
    want = 0
    for off, ln, _ in spans:
        check(off == want, f"tiling broken at {off:#x} (want {want:#x})")
        want += ln
    check(want == mem_size, f"tile {want:#x} != mem_size {mem_size:#x}")
    return spans


def tail(path, n=25):
    try:
        return "\n".join(Path(path).read_text(errors="replace").splitlines()[-n:])
    except OSError:
        return "(unreadable)"


def main():
    out = Path(os.environ.get("OUT", "/mnt/disk/agentstate/p46-live-split-eq"))
    for name in ("firecracker", "nydusd"):
        r = subprocess.run(["pgrep", "-x", name], capture_output=True)
        check(r.returncode != 0, f"leftover {name} — kill it first")
    for b in (FC, NYDUSD, MEMSNAP):
        check(b.is_file(), f"missing {b} (build memsnap first)")
    for f in (FIX / IID / "boot.rafs", FIX / "vmlinuz-dax",
              FIX / "irfs-block-overlay"):
        check(f.exists(), f"missing fixture {f}")

    shutil.rmtree(out, ignore_errors=True)
    out.mkdir(parents=True)
    summary = out / "summary.txt"

    # --- nydusd (agentvfs store; the p42 shape minus the block arm) --------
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
    # a store root for the splits (separate from the daemon's CAS store:
    # MemStore::open requires a pack-layout root). The vmstate comes from
    # FC's own snapshot below — one vmstate for both splits.
    split_store = out / "memstore"
    split_store.mkdir()
    (split_store / "version").write_bytes(b"2\n")

    fc = None
    try:
        for _ in range(150):
            if (out / "api.sock").exists():
                break
            time.sleep(0.2)
        check((out / "api.sock").exists(),
              f"nydusd never came up:\n{tail(out / 'nydusd.log')}")

        # --- guest: mount the virtiofs side, dirty a spread, park ----------
        irfs = out / "irfs"
        shutil.copytree(FIX / "irfs-block-overlay", irfs)
        (irfs / "init").write_text(
            "#!/bin/busybox sh\n"
            "/bin/busybox --install -s /bin\n"
            "mkdir -p /proc /sys /dev /shm /mnt/agentvfs\n"
            "mount -t proc proc /proc\n"
            "mount -t sysfs sysfs /sys\n"
            "mount -t devtmpfs devtmpfs /dev\n"
            "mount -t tmpfs tmpfs /shm\n"
            "mount -t virtiofs -o ro agentvfs /mnt/agentvfs\n"
            "i=0; while [ $i -lt 4096 ]; do dd if=/dev/urandom of=/shm/w$i "
            "bs=4096 count=1 status=none 2>/dev/null; i=$((i+16)); done\n"
            "sync\n"
            "echo P46EQ_READY\n"
            "exec sh -c 'while :; do sleep 3600; done'\n")
        (irfs / "init").chmod(0o755)
        with open(out / "irfs.cpio.gz", "wb") as f:
            subprocess.run(["sh", "-c",
                           f"cd {irfs} && find . | cpio -o -H newc --quiet | gzip"],
                           stdout=f, check=True)

        guest_log = open(out / "guest.log", "wb")
        fc_log = open(out / "fc.log", "wb")
        fc = subprocess.Popen(
            [str(FC), "--api-sock", str(out / "fc.sock"),
             "--id", f"p46eq-{os.getpid()}"],
            stdin=subprocess.DEVNULL, stdout=guest_log, stderr=fc_log, cwd=out)

        def fcapi(method, path, body=None):
            cmd = ["curl", "-sS", "--unix-socket", str(out / "fc.sock"),
                   "-X", method, "-H", "Content-Type: application/json"]
            if body is not None:
                cmd += ["--data-raw", json.dumps(body)]
            cmd += [f"http://localhost{path}"]
            r = subprocess.run(cmd, capture_output=True, text=True)
            check(r.returncode == 0, f"fc {method} {path}: {r.stderr}")
            return r.stdout

        for _ in range(100):
            if (out / "fc.sock").exists():
                break
            time.sleep(0.1)
        check((out / "fc.sock").exists(),
              f"FC socket never appeared:\n{tail(out / 'fc.log')}")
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
            g = (out / "guest.log").read_bytes()
            if b"P46EQ_READY" in g:
                break
            if b"Kernel panic" in g:
                raise AssertionError(f"guest panicked:\n{g[-2000:].decode(errors='replace')}")
            check(fc.poll() is None, f"FC died:\n{tail(out / 'fc.log')}")
            time.sleep(0.2)
        check(b"P46EQ_READY" in (out / "guest.log").read_bytes(),
              f"guest never ready:\n{tail(out / 'guest.log')}")
        time.sleep(2)

        maps = Path(f"/proc/{fc.pid}/maps").read_text()
        spans = parse_guest_mem_maps(maps, MEM_SIZE)
        log(f"maps: {len(spans)} guest_mem region(s) tiling [0,{MEM_SIZE:#x})")

        # ---- the paused instant ------------------------------------------
        fcapi("PATCH", "/vm", {"state": "Paused"})
        try:
            # ONE vmstate for both splits — the manifest embeds it verbatim
            # (mtail), so different vmstate bytes would differ the manifests
            # even with identical memory. FC writes it (with the Diff mem
            # file) first; both splits then run on the same frozen memory.
            t_snap0 = time.perf_counter()
            fcapi("PUT", "/snapshot/create", {
                "snapshot_path": str(out / "snap.vmstate.fc"),
                "mem_file_path": str(out / "snap.mem"),
                "snapshot_type": "Diff"})
            t_snap = time.perf_counter() - t_snap0
            check((out / "snap.mem").stat().st_size == MEM_SIZE,
                  "Diff mem file size wrong")
            vmstate = out / "snap.vmstate.fc"
            log(f"FC Diff snapshot written in {t_snap*1e3:.0f} ms "
                f"(vmstate {vmstate.stat().st_size} B, mem 4 GiB)")

            # LIVE: the spawner brokers the memfd, memsnap gets it by fd
            fdno = None
            for ent in os.listdir(f"/proc/{fc.pid}/fd"):
                try:
                    if os.readlink(f"/proc/{fc.pid}/fd/{ent}") == \
                            "/memfd:guest_mem (deleted)":
                        fdno = int(ent)
                        break
                except OSError:
                    continue
            check(fdno is not None, "no guest_mem fd in FC's table")
            pidfd = syscall(SYS_pidfd_open, fc.pid, 0)
            memfd = syscall(SYS_pidfd_getfd, pidfd, fdno, 0)
            os.close(pidfd)
            check(os.fstat(memfd).st_size == MEM_SIZE, "memfd size wrong")

            live_cmd = [str(MEMSNAP), "split", "--firecracker",
                        "--mem-file", "/dev/null",  # unused in --live
                        "--vmstate", str(vmstate),
                        "--store", str(split_store),
                        "--fs-root", "none",
                        "--live", "--pid", str(fc.pid),
                        "--memfd-fd", str(memfd),
                        "--mem-size", str(MEM_SIZE)]
            t_live0 = time.perf_counter()
            r = subprocess.run(live_cmd, pass_fds=(memfd,),
                               capture_output=True, text=True)
            t_live = time.perf_counter() - t_live0
            os.close(memfd)
            check(r.returncode == 0, f"live split failed: {r.stderr}")
            m_live = r.stdout.strip()
            check(len(m_live) == 64, f"live split stdout: {r.stdout!r}")

            # FILE: the stock path over the Diff mem file FC just wrote
            t_file0 = time.perf_counter()
            r = subprocess.run(
                [str(MEMSNAP), "split", "--firecracker",
                 "--mem-file", str(out / "snap.mem"),
                 "--vmstate", str(vmstate),
                 "--store", str(split_store),
                 "--fs-root", "none"],
                capture_output=True, text=True)
            t_file = time.perf_counter() - t_file0
            check(r.returncode == 0, f"file split failed: {r.stderr}")
            m_file = r.stdout.strip()

            # present-set census (evidence, not a gate): SEEK_DATA pages in
            # the Diff file vs mincore-resident pages in the memfd
            def file_present_pages():
                fd = os.open(out / "snap.mem", os.O_RDONLY)
                try:
                    n, off = 0, 0
                    while off < MEM_SIZE:
                        try:
                            d = os.lseek(fd, off, os.SEEK_DATA)
                        except OSError:
                            break
                        try:
                            h = os.lseek(fd, d, os.SEEK_HOLE)
                        except OSError:
                            h = MEM_SIZE
                        n += (h - d) // PAGE
                        off = h
                    return n
                finally:
                    os.close(fd)
            fpp = file_present_pages()
        finally:
            fcapi("PATCH", "/vm", {"state": "Resumed"})

        eq = m_live == m_file
        lines = [
            f"VM: {MEM_MIB} MiB, vcpu 2, 1 vhost-user fs device "
            f"(fixture {IID}), paused at a quiescent guest",
            f"live  manifest: {m_live}",
            f"file  manifest: {m_file}",
            f"byte-identical: {eq}",
            f"Diff file present pages (SEEK_DATA): {fpp} "
            f"({fpp*100//(MEM_SIZE//PAGE)}% of {MEM_SIZE//PAGE})",
            f"walls: FC Diff write {t_snap*1e3:.0f} ms | live split "
            f"{t_live*1e3:.0f} ms | file split {t_file*1e3:.0f} ms "
            f"(file total {(t_snap+t_file)*1e3:.0f} ms)",
            f"memsnap: {MEMSNAP}",
        ]
        for l in lines:
            print(f"  {l}")
        summary.write_text("\n".join(lines) + "\n")
        if not eq:
            # diagnosis: join both manifests and compare the memory images
            for tag, m in (("live", m_live), ("file", m_file)):
                subprocess.run(
                    [str(MEMSNAP), "join", "--firecracker", "--manifest", m,
                     "--store", str(split_store), "--out", str(out / f"join-{tag}.mem")],
                    check=True, capture_output=True, text=True)
            j = subprocess.run(["cmp", str(out / "join-live.mem"),
                                str(out / "join-file.mem")], capture_output=True)
            joined_eq = j.returncode == 0
            print(f"  join cmp identical: {joined_eq} "
                  f"{'' if joined_eq else j.stdout.decode() + j.stderr.decode()}")
            with summary.open("a") as f:
                f.write(f"join cmp identical: {joined_eq}\n")
        check(eq, "MANIFESTS DIFFER — the live split is not equivalent")
        log("P46EQ_PASS manifests byte-identical")
    finally:
        if fc is not None:
            fc.terminate()
            try:
                fc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                fc.kill()
                fc.wait()
        nydusd.terminate()
        try:
            nydusd.wait(timeout=10)
        except subprocess.TimeoutExpired:
            nydusd.kill()
            nydusd.wait()
    for name in ("firecracker", "nydusd"):
        r = subprocess.run(["pgrep", "-x", name], capture_output=True)
        check(r.returncode != 0, f"{name} still running after teardown")
    log("teardown clean")


if __name__ == "__main__":
    main()
