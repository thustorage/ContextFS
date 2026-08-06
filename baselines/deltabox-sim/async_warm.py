# SPDX-License-Identifier: Apache-2.0
"""Async-warm (paper §4.2.2): pre-pay CoW faults off the agent's critical path.

After a template fork, every page of the child is CoW-shared with the
frozen template. This thread — running in the orchestrator (GSD analog),
pinned to a CPU off the agent's — walks the child's anonymous writable
VMAs and reads-then-rewrites one byte per page via /proc/<pid>/mem,
forcing the kernel to privatize the page in the child while keeping the
contents bit-identical. Pages already privatized when the agent later
writes them cause no fault; pages not yet reached follow the normal CoW
path, so the worst case degenerates to plain CoW (no penalty).
"""

import os
import threading

_PAGE = 4096


def writable_anon_vmas(pid):
    """Yield (start, end) for anonymous writable VMAs of pid. Empty if the
    process exits mid-read (warm target killed by the next state verb)."""
    try:
        with open(f"/proc/{pid}/maps") as fh:
            lines = list(fh)
    except (FileNotFoundError, ProcessLookupError):
        return
    for line in lines:
        parts = line.split()
        if len(parts) < 2:
            continue
        rng, perms = parts[0], parts[1]
        if not perms.startswith("rw"):
            continue
        path = parts[5] if len(parts) >= 6 else ""
        if path and not path.startswith("["):  # file-backed: skip
            continue
        if path in ("[vvar]", "[vsyscall]"):
            continue
        start, end = (int(x, 16) for x in rng.split("-"))
        yield start, end


class AsyncWarm(threading.Thread):
    """One-shot warming pass over pid's writable anonymous pages.

    stats: dict updated with pages_ok / pages_fail / bytes. Optionally
    pinned to `cpu` (an integer core id) to stay off the agent's CPU.
    """

    def __init__(self, pid, stats, cpu=None):
        super().__init__(daemon=True)
        self.pid = pid
        self.stats = stats
        self.cpu = cpu
        self._stop = threading.Event()

    def stop(self):
        self._stop.set()

    def run(self):
        if self.cpu is not None:
            try:
                os.sched_setaffinity(0, {self.cpu})
            except OSError:
                pass
        try:
            mem = os.open(f"/proc/{self.pid}/mem", os.O_RDWR)
        except OSError as e:
            self.stats["error"] = str(e)
            return
        ok = fail = 0
        try:
            for start, end in writable_anon_vmas(self.pid):
                for off in range(start, end, _PAGE):
                    if self._stop.is_set():
                        self.stats["stopped_early"] = True
                        break
                    try:
                        b = os.pread(mem, 1, off)
                        if b:
                            os.pwrite(mem, b, off)
                            ok += 1
                    except OSError:
                        fail += 1
                if self._stop.is_set():
                    break
        except (FileNotFoundError, ProcessLookupError):
            self.stats["died_mid_warm"] = True
        finally:
            os.close(mem)
        self.stats["pages_ok"] = ok
        self.stats["pages_fail"] = fail
        self.stats["bytes"] = ok * _PAGE
