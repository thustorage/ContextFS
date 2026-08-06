# SPDX-License-Identifier: Apache-2.0
"""DeltaCR-sim dump/restore path: stock CRIU orchestration.

The paper's DeltaCR "layers over existing CRIU primitives (incremental
dump, lazy-pages, userfaultfd, soft-dirty)" — no patched CRIU is needed,
and this module uses stock ones:

  checkpoint (async): criu dump --track-mem --prev-images-dir=<prev>
                      --leave-running -t <pid> -D <tmpfs images dir>
  slow-path restore:  criu lazy-pages serving the image chain +
                      criu restore --lazy-pages

The control channel of the driver is file+signal based (see driver.py),
so the dumped tree holds no external sockets and stock CRIU needs no
--external workarounds. If criu is absent, every entry point raises
CriuUnavailable and the gate stamps its arm SKIP (gate11 dormant-arm
precedent).
"""

import os
import shutil
import subprocess
import time

CRIU = shutil.which("criu")


class CriuUnavailable(RuntimeError):
    pass


def available():
    return CRIU is not None


def version():
    if not available():
        return None
    p = subprocess.run([CRIU, "--version"], capture_output=True, text=True)
    return p.stdout.strip()


def _require():
    if not available():
        raise CriuUnavailable("criu not installed (R4 recon pending)")


def incremental_dump(pid, images_dir, prev_images_dir=None, log_extra=""):
    """One incremental dump of process tree `pid` into images_dir.

    --track-mem turns on soft-dirty incremental tracking (must be present
    from the first dump); --leave-running resumes the process when the
    dump completes, so the agent's only blocking window is CRIU's own
    SIGSTOP barrier. The parent link is recorded RELATIVE so the chain
    stays resolvable at restore time (criu warns that absolute parent
    links may not work on restore). Returns (returncode, wall_us); a
    negative wall_us signals the full-dump fallback fired (D6).
    """
    _require()
    os.makedirs(images_dir, exist_ok=True)
    argv = [CRIU, "dump", "-t", str(pid), "-D", images_dir,
            "--track-mem", "--leave-running", "--shell-job",
            "-o", "dump" + log_extra + ".log"]
    if prev_images_dir:
        argv += ["--prev-images-dir",
                 os.path.relpath(prev_images_dir, images_dir)]
    t0 = time.monotonic_ns()
    p = subprocess.run(argv, capture_output=True, text=True)
    wall_us = (time.monotonic_ns() - t0) // 1000
    if p.returncode != 0 and prev_images_dir:
        # cross-fork incremental chains are off-label for stock CRIU; on
        # refusal, wipe the partial dump and retry as a full dump (the
        # caller turns the negative wall time into a findings row). Dumps
        # are async-masked, so the extra bytes stay off the critical path.
        for entry in os.listdir(images_dir):
            os.unlink(os.path.join(images_dir, entry))
        argv = [CRIU, "dump", "-t", str(pid), "-D", images_dir,
                "--track-mem", "--leave-running", "--shell-job",
                "-o", "dump-full" + log_extra + ".log"]
        t0 = time.monotonic_ns()
        p = subprocess.run(argv, capture_output=True, text=True)
        wall_us = -((time.monotonic_ns() - t0) // 1000)
    return p.returncode, wall_us


def lazy_restore(images_dir):
    """SLOW-PATH RESTORE — currently EAGER, see D8.

    Starts `criu restore` from the image dir (tmpfs, so eager page-in is
    fast) and returns the process handle immediately; the restore process
    stays alive as the restored tree's companion parent and exits with
    the tree. Success is signaled by the restored workload re-registering
    with the orchestrator; an early non-zero exit means failure.

    D8 deviation: the paper's slow path is `criu restore --lazy-pages`
    (uffd-served, ~8 ms). The sim restores eagerly — the uffd handshake
    (socket + companion) proved flaky under repetition on stock 4.1.1,
    and a hung lazy fault fails LOUD (registration timeout) rather than
    measuring anything. Eager is slower than the paper's cited slow path,
    never faster. Returns (restore_proc, None).
    """
    _require()
    workdir = os.path.join(images_dir, ".restore")
    os.makedirs(workdir, exist_ok=True)
    # status goes to a file, never a pipe: the restored tree inherits
    # criu's fds, and a pipe would hold EOF open until the tree exits
    status = open(os.path.join(workdir, "restore.status"), "w")
    rp = subprocess.Popen(
        [CRIU, "restore", "-D", images_dir, "--shell-job",
         "--work-dir", workdir, "-o", "restore.log"],
        stdin=subprocess.DEVNULL, stdout=status, stderr=status,
        start_new_session=True)
    return rp, None
