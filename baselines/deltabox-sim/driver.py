# SPDX-License-Identifier: Apache-2.0
"""deltabox-sim replay driver — the "agent" process (paper's agent.py analog).

Single-threaded by construction (the paper keeps the agent strictly
single-threaded so fork() stays safe). Holds a synthetic agent heap
(~heap_mb of live Python objects = process state), executes workload
steps against the workspace, and implements the template-fork shim:

  checkpoint verb: at a quiescent point (no step in flight) the driver
    forks itself; the parent self-suspends as the checkpoint's frozen
    template, the child returns as the new active driver. Mirrors the
    paper's control-FIFO self-fork exactly.

  template loop: park in signal.pause(); on SIGUSR1 read a go-file
    ({mode: restore} or {mode: fanout, n: N}) and fork the requested
    children, then keep parked (the template survives restores, like the
    paper's pool entry, until the orchestrator evicts it with SIGKILL).

Control channel: file mailbox + signals only — no sockets, no pipes held
across checkpoints — so stock CRIU dumps the tree with no --external
workarounds (deviation D4: no NPD, replay has no live network).

Slow-path note: a CRIU restore of the checkpoint dump resumes this process
inside the checkpoint handler's go-file wait; it then re-executes the fork,
which re-creates the checkpoint's template (the paper's "refrozen into the
template pool" behavior) and returns the child as the active driver.
"""

import argparse
import json
import os
import random
import signal
import subprocess
import sys
import time

_woke = False


def _on_usr1(signum, frame):
    global _woke
    _woke = True


def _reap_children(signum, frame):
    """Template-side zombie collection. A template's forked children (past
    active drivers) get SIGKILLed by the orchestrator on rollback; while
    the template lives they sit as zombies and their pids stay pinned —
    which would make a later criu restore of those pids EEXIST. Templates
    never run subprocesses, so reaping here is safe."""
    while True:
        try:
            pid, _ = os.waitpid(-1, os.WNOHANG)
        except ChildProcessError:
            return
        if pid <= 0:
            return


def _write_json(path, obj):
    tmp = path + f".tmp{os.getpid()}"
    with open(tmp, "w") as fh:
        json.dump(obj, fh)
    os.replace(tmp, path)


def _wait_file(path, poll_s=0.0002):
    """Park until `path` exists; SIGUSR1 just shortens the poll."""
    global _woke
    while not os.path.exists(path):
        if _woke:
            _woke = False
        else:
            time.sleep(poll_s)


class Driver:
    def __init__(self, run_dir, workspace, heap_mb, label=None, slot=""):
        self.run_dir = run_dir
        self.workspace = workspace
        self.slot = slot  # "" for the primary active, "-fanout-<i>" for children
        self.label = label
        self.rng = random.Random(1234)
        # Synthetic agent state: conversation history / parsed outputs stand-in.
        self.heap = [bytearray(os.urandom(1024))
                     for _ in range(heap_mb * 1024)]
        self.held_fds = {}  # probe A1/A2: fds held across state verbs

    # ------------------------------------------------------------ helpers

    def _minor_faults(self):
        with open("/proc/self/stat") as fh:
            return int(fh.read().split()[9])

    def _register(self, kind, label):
        _write_json(os.path.join(self.run_dir, f"{kind}-{label}{self.slot}.json"),
                    {"pid": os.getpid(), "label": label, "slot": self.slot,
                     "ts": time.time()})

    # -------------------------------------------------------- verb: exec

    def do_exec(self, cmd):
        t0 = time.monotonic_ns()
        p = subprocess.run(["/bin/bash", "-c", cmd], cwd=self.workspace,
                           capture_output=True, text=True)
        return {"rc": p.returncode, "out_tail": p.stdout[-2000:],
                "err_tail": p.stderr[-2000:],
                "t_exec_us": (time.monotonic_ns() - t0) // 1000}

    def do_write(self, relpath, size_kb, content="repeat"):
        p = os.path.join(self.workspace, relpath)
        os.makedirs(os.path.dirname(p) or ".", exist_ok=True)
        block = (content * 1024)[:1024].encode()
        with open(p, "wb") as fh:
            for _ in range(size_kb):
                fh.write(block)
        return {"bytes": size_kb * 1024}

    def do_dirty(self, mb):
        """Dirty mb MiB of the agent heap (post-restore CoW workload)."""
        t0 = time.monotonic_ns()
        f0 = self._minor_faults()
        n_pages = mb * 1024  # touch ~mb MiB of 1 KiB heap objects
        for i in range(n_pages):
            obj = self.heap[self.rng.randrange(len(self.heap))]
            obj[0] = (obj[0] + 1) & 0xFF
        return {"minor_faults_delta": self._minor_faults() - f0,
                "t_exec_us": (time.monotonic_ns() - t0) // 1000}

    def do_heap_hash(self):
        """Memory-consistency oracle: hash the live heap. Must be identical
        after any correct restore of the checkpoint's process state."""
        import hashlib
        h = hashlib.sha256()
        for obj in self.heap:
            h.update(obj[:16])
        return {"heap_sha256": h.hexdigest()}

    def do_hold_open(self, relpath):
        """Probe A1/A2: open a workspace file and keep the fd across verbs."""
        fd = os.open(os.path.join(self.workspace, relpath), os.O_RDWR | os.O_CREAT)
        self.held_fds[relpath] = fd
        return {"fd": fd}

    def do_held_read(self, relpath):
        fd = self.held_fds[relpath]
        os.lseek(fd, 0, os.SEEK_SET)
        data = os.read(fd, 1 << 20)
        with open(os.path.join(self.workspace, relpath), "rb") as fh:
            fresh = fh.read()
        return {"held_len": len(data), "fresh_len": len(fresh),
                "match": data == fresh}

    def do_spawn_bg(self, cmd):
        """Probe A2: background subprocess deliberately in flight across
        state verbs."""
        p = subprocess.Popen(["/bin/bash", "-c", cmd], cwd=self.workspace,
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        return {"bg_pid": p.pid}

    # ------------------------------------------------- checkpoint / forks

    def do_checkpoint(self, label, seq):
        """Two-stage checkpoint (paper §3.3): stage 1 tells the
        orchestrator we are at a quiescent point; the orchestrator then
        runs the async CRIU dump and the fs layer switch, and only then
        creates the fork go file. Stage 2 self-forks: parent freezes as
        the checkpoint's template, child returns active."""
        _write_json(os.path.join(self.run_dir, f"res{self.slot}-{seq}.json"),
                    {"seq": seq, "verb": "checkpoint", "ok": True,
                     "stage": "ready"})
        go = os.path.join(self.run_dir, "templates", f"ckpt-{label}.go")
        _wait_file(go)
        t0 = time.monotonic_ns()
        pid = os.fork()
        if pid > 0:
            self._template_loop(label)
            os._exit(0)  # template exits on a "die" request
        # child: new active driver. If this process was just CRIU-restored
        # from the checkpoint's dump chain, say so (slow-path registration).
        if os.path.exists(os.path.join(self.run_dir, "criu-restored.flag")):
            self._register("restored", label)
        return {"forked": True, "template_pid": os.getppid(),
                "child_pid": os.getpid(), "stage": "done",
                "t_fork_us": (time.monotonic_ns() - t0) // 1000}

    def _template_loop(self, label):
        signal.signal(signal.SIGUSR1, _on_usr1)
        signal.signal(signal.SIGCHLD, _reap_children)
        self._register("template", label)
        go = os.path.join(self.run_dir, "templates", f"{label}.go")
        while True:
            _wait_file(go)
            try:
                with open(go) as fh:
                    req = json.load(fh)
            except (json.JSONDecodeError, FileNotFoundError):
                continue
            mode = req.get("mode", "restore")
            if mode == "die":
                os.remove(go)
                return
            if mode == "restore":
                pid = os.fork()
                if pid == 0:
                    self.slot = req.get("slot", "")
                    self._register("restored", label)
                    self.run()      # child: fresh active main loop
                    os._exit(0)
            elif mode == "fanout":
                for i in range(int(req["n"])):
                    pid = os.fork()
                    if pid == 0:
                        self.slot = f"-fanout-{i}"
                        self.workspace = req["workspaces"][i]
                        self._register("fanout", f"{label}-{i}")
                        self.run()  # child: fresh active main loop
                        os._exit(0)
            # request consumed; stay parked as the template
            os.remove(go)
            global _woke
            _woke = False

    # ------------------------------------------------------------ mainloop

    def _next_cmd(self):
        """Poll for the lowest-seq cmd file addressed to this slot.

        The mailbox is one file per command (cmd<slot>-<seq>.json), never
        rewritten in place — so a driver re-completing an old verb after a
        criu restore can never unlink the orchestrator's next command."""
        prefix = f"cmd{self.slot}-"
        while True:
            best = None
            for fn in os.listdir(self.run_dir):
                if fn.startswith(prefix) and fn.endswith(".json"):
                    try:
                        seq = int(fn[len(prefix):-5])
                    except ValueError:
                        continue
                    if best is None or seq < best[0]:
                        best = (seq, fn)
            if best is not None:
                try:
                    with open(os.path.join(self.run_dir, best[1])) as fh:
                        return best[0], best[1], json.load(fh)
                except (FileNotFoundError, json.JSONDecodeError):
                    continue
            global _woke
            if _woke:
                _woke = False
            else:
                time.sleep(0.0002)

    def _answer(self, seq, res):
        _write_json(os.path.join(self.run_dir,
                                 f"res{self.slot}-{seq}.json"), res)

    def run(self):
        signal.signal(signal.SIGUSR1, _on_usr1)
        # the active driver forks subprocesses (exec verbs); it must NOT
        # inherit the template's SIGCHLD reaper — subprocess waits on its
        # own children
        signal.signal(signal.SIGCHLD, signal.SIG_DFL)
        while True:
            seq, fn, cmd = self._next_cmd()
            verb = cmd.get("verb")
            res = {"seq": seq, "verb": verb, "ok": True}
            try:
                if verb == "exec":
                    res.update(self.do_exec(cmd["cmd"]))
                elif verb == "write":
                    res.update(self.do_write(cmd["path"], int(cmd["size_kb"])))
                elif verb == "edit":
                    res.update(self.do_write(cmd["path"], int(cmd["size_kb"]),
                                             content="edit"))
                elif verb == "dirty":
                    res.update(self.do_dirty(int(cmd["mb"])))
                elif verb == "heap-hash":
                    res.update(self.do_heap_hash())
                elif verb == "hold-open":
                    res.update(self.do_hold_open(cmd["path"]))
                elif verb == "held-read":
                    res.update(self.do_held_read(cmd["path"]))
                elif verb == "spawn-bg":
                    res.update(self.do_spawn_bg(cmd["cmd"]))
                elif verb == "think":
                    time.sleep(float(cmd["seconds"]))
                elif verb == "checkpoint":
                    res.update(self.do_checkpoint(cmd["label"], seq))
                elif verb == "exit":
                    self._answer(seq, res)
                    try:
                        os.remove(os.path.join(self.run_dir, fn))
                    except FileNotFoundError:
                        pass
                    return
                else:
                    res.update(ok=False, error=f"unknown verb {verb}")
            except Exception as e:  # keep the driver alive on step failure
                res.update(ok=False, error=repr(e))
            self._answer(seq, res)
            try:
                os.remove(os.path.join(self.run_dir, fn))
            except FileNotFoundError:
                pass


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--run-dir", required=True)
    ap.add_argument("--workspace", required=True)
    ap.add_argument("--heap-mb", type=int, default=40)
    ap.add_argument("--label", default=None)
    ap.add_argument("--slot", default="")
    args = ap.parse_args()
    os.makedirs(os.path.join(args.run_dir, "templates"), exist_ok=True)
    drv = Driver(args.run_dir, args.workspace, args.heap_mb,
                 label=args.label, slot=args.slot)
    drv._register("active", args.label or "boot")
    drv.run()


if __name__ == "__main__":
    main()
