# SPDX-License-Identifier: Apache-2.0
"""GSD-sim: orchestrator for deltabox-sim (paper's Guest State Daemon analog).

Owns the DeltaFS-sim backend, the CRIU dump worker, the bounded LRU
template pool, and the async-warm thread; drives the replay driver over a
file mailbox. Implements the coupled checkpoint/restore protocol:

  checkpoint k: driver signals quiescence -> CRIU incremental dump (async)
    and DeltaFS-sim layer switch (concurrent, inside the dump's SIGSTOP
    window) -> go file -> driver self-forks: parent freezes as template_k,
    child continues active. Agent-perceived blocking ~= the dump window,
    which the harness replays under the think gap (inference masking).

  rollback k (fast): SIGKILL the active tree (minus templates) -> layer
    switch to k's stack (concurrent with) -> SIGUSR1 template_k -> it
    forks the new active -> async-warm starts pre-paying its CoW faults.

  rollback k (slow, template evicted): same but the process half comes
    from `criu restore --lazy-pages` on k's dump chain; the resumed driver
    re-executes its checkpoint fork, refreezing a template for k.

Emits perop rows matching the parent spec's schema, with both D1-raw
(measured remount) and mechanism timings kept separate — never blended.
"""

import json
import os
import signal
import subprocess
import sys
import threading
import time

import async_warm
import criu_worker
from overlay_backend import OverlayBackend, _sanitize

_HERE = os.path.dirname(os.path.abspath(__file__))


def _now_us():
    return time.monotonic_ns() // 1000


def _read_json(path, timeout_s=30):
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        try:
            with open(path) as fh:
                return json.load(fh)
        except (FileNotFoundError, json.JSONDecodeError):
            time.sleep(0.0002)
    raise TimeoutError(f"no reply at {path}")


def _wait_new_file(path, min_ts, timeout_s=30):
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        try:
            st = os.stat(path)
            if st.st_mtime > min_ts:
                with open(path) as fh:
                    return json.load(fh)
        except (FileNotFoundError, json.JSONDecodeError):
            pass
        time.sleep(0.0002)
    raise TimeoutError(f"no file {path} newer than {min_ts}")


def rss_bytes(pid):
    try:
        with open(f"/proc/{pid}/statm") as fh:
            return int(fh.read().split()[1]) * 4096
    except (FileNotFoundError, IndexError, ValueError):
        return 0


def _pid_children():
    kids = {}
    for pid in filter(str.isdigit, os.listdir("/proc")):
        try:
            with open(f"/proc/{pid}/stat") as fh:
                parts = fh.read().rsplit(")", 1)
                ppid = int(parts[1].split()[1])
            kids.setdefault(ppid, []).append(int(pid))
        except (FileNotFoundError, IndexError, ValueError):
            continue
    return kids


def subtree_pids(root):
    kids = _pid_children()
    out, stack = [], [root]
    while stack:
        p = stack.pop()
        out.append(p)
        stack.extend(kids.get(p, ()))
    return out


def reap_zombies():
    """The orchestrator is the container's pid-1 analog for every orphaned
    template/driver generation — reparented corpses collect here. CRIU
    restore needs the original pids free, so reap before slow restores."""
    while True:
        try:
            pid, _ = os.waitpid(-1, os.WNOHANG)
        except ChildProcessError:
            return
        if pid <= 0:
            return


def kill_and_wait(pids, timeout_s=5):
    """SIGKILL then block until the pids are dead. Zombies count as dead:
    a zombie held by a still-living template is unreapable from here, but
    it is dead, and its pid frees when the template dies and the corpse
    reparents to the orchestrator (reaped by reap_zombies)."""
    for pid in pids:
        try:
            os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    pending = set(pids)
    deadline = time.monotonic() + timeout_s
    while pending and time.monotonic() < deadline:
        reap_zombies()
        for pid in list(pending):
            try:
                with open(f"/proc/{pid}/stat") as fh:
                    state = fh.read().rsplit(")", 1)[1].split()[0]
                if state == "Z":
                    pending.discard(pid)
            except (FileNotFoundError, IndexError):
                pending.discard(pid)
        if pending:
            time.sleep(0.001)
    return not pending


class Orchestrator:
    def __init__(self, root, base_src=None, heap_mb=40, tpl_max=8,
                 use_criu=True, warm_cpu=None):
        self.root = os.path.abspath(root)
        self.run_dir = os.path.join(self.root, "run")
        self.img_root = os.path.join(self.root, "img")
        os.makedirs(self.run_dir, exist_ok=True)
        os.makedirs(os.path.join(self.run_dir, "templates"), exist_ok=True)
        os.makedirs(self.img_root, exist_ok=True)
        self.backend = OverlayBackend(self.root, base_src)
        self.heap_mb = heap_mb
        self.tpl_max = tpl_max
        self.use_criu = use_criu and criu_worker.available()
        self.warm_cpu = warm_cpu
        self.pool = {}          # label -> {"pid": int, "used": int}
        self._pool_tick = 0
        self.ckpt_seq = {}      # label -> mailbox seq of its checkpoint
        self.ckpt_pid = {}      # label -> pid dumped at its checkpoint
        self.ckpt_images = {}   # label -> images dir
        self.active_pid = None
        self.driver_proc = None
        self.rows = []
        self.findings = []
        self._warm_threads = []
        self._lazy_daemons = []
        self._d6_logged = False
        self._seq = 0
        # defensive: a stray SIGUSR1 must never take down the orchestrator
        signal.signal(signal.SIGUSR1, signal.SIG_IGN)
        self._criu_mount_tmpfs()

    # ------------------------------------------------------- environment

    def _criu_mount_tmpfs(self):
        """Dump images live on tmpfs (the paper's snapshot storage layout)."""
        mounted = False
        with open("/proc/self/mounts") as fh:
            mounted = any(l.split()[1] == self.img_root for l in fh)
        if not mounted:
            subprocess.run(["/bin/mount", "-t", "tmpfs", "tmpfs", self.img_root],
                           check=False)

    # --------------------------------------------------------- lifecycle

    def start(self):
        log = open(os.path.join(self.run_dir, "driver.log"), "ab")
        # NOTE: no start_new_session — a session-leader driver's struct pid
        # stays pinned by its session/group while any descendant lives,
        # and criu's clone3(set_tid) then EEXISTs on slow restore.
        self.driver_proc = subprocess.Popen(
            [sys.executable, os.path.join(_HERE, "driver.py"),
             "--run-dir", self.run_dir, "--workspace", self.backend.ws,
             "--heap-mb", str(self.heap_mb)],
            stdin=subprocess.DEVNULL, stdout=log, stderr=log)
        reg = _read_json(os.path.join(self.run_dir, "active-boot.json"))
        self.active_pid = reg["pid"]
        return self.active_pid

    def close(self):
        for label in list(self.pool):
            self._evict(label)
        if self.active_pid:
            try:
                self._send("exit", {})
                time.sleep(0.05)
            except Exception:
                pass
            for pid in subtree_pids(self.active_pid):
                try:
                    os.kill(pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
        for lp in self._lazy_daemons:
            lp.terminate()
        self.backend.close()

    # ------------------------------------------------------- mailbox I/O

    def _send(self, verb, extra, slot=""):
        self._seq += 1
        seq = self._seq
        cmd = {"verb": verb, "seq": seq}
        cmd.update(extra)
        # one file per command, never rewritten in place — a driver
        # re-completing an old verb after a criu restore can then never
        # unlink the next command (mailbox TOCTOU)
        cmd_path = os.path.join(self.run_dir, f"cmd{slot}-{seq}.json")
        tmp = cmd_path + ".tmp"
        with open(tmp, "w") as fh:
            json.dump(cmd, fh)
        os.replace(tmp, cmd_path)
        pid = self.active_pid if slot == "" else None
        if pid:
            try:
                os.kill(pid, signal.SIGUSR1)
            except ProcessLookupError:
                pass
        return seq

    def _wait_res(self, seq, slot="", stage=None, timeout_s=120):
        res_path = os.path.join(self.run_dir, f"res{slot}-{seq}.json")
        deadline = time.monotonic() + timeout_s
        while time.monotonic() < deadline:
            try:
                with open(res_path) as fh:
                    res = json.load(fh)
                if stage is None or res.get("stage") == stage:
                    return res
            except (FileNotFoundError, json.JSONDecodeError):
                pass
            time.sleep(0.0002)
        diag = ""
        pid = self.active_pid
        if pid:
            try:
                with open(f"/proc/{pid}/stat") as fh:
                    d = fh.read()
                diag = (f"active={pid} state={d.rsplit(')', 1)[1].split()[0]} "
                        f"wchan={open(f'/proc/{pid}/wchan').read()}")
            except OSError:
                diag = f"active={pid} GONE"
        try:
            diag += f" rundir={sorted(os.listdir(self.run_dir))}"
            cmd_path = os.path.join(self.run_dir, f"cmd{slot}-{seq}.json")
            if os.path.exists(cmd_path):
                with open(cmd_path) as fh:
                    diag += f" cmd={fh.read()[:120]}"
            if os.path.exists(res_path):
                with open(res_path) as fh:
                    diag += f" res={fh.read()[:160]}"
        except OSError:
            pass
        raise TimeoutError(f"res seq={seq} slot={slot!r} stage={stage} {diag}")

    # ------------------------------------------------------------- verbs

    def passthrough(self, verb, extra=None, slot="", record=None):
        extra = dict(extra or {})
        t0 = _now_us()
        seq = self._send(verb, extra, slot=slot)
        res = self._wait_res(seq, slot=slot)
        lat = _now_us() - t0
        if record:
            self._row(record, verb, lat, ok=res.get("ok", False),
                  extra={k: v for k, v in res.items()
                         if k not in ("seq", "verb", "ok")})
        return res

    def checkpoint(self, label, record=None):
        label = _sanitize(label)
        t0 = _now_us()
        t0_wall = time.time()
        dumped_pid = self.active_pid
        seq = self._send("checkpoint", {"label": label})
        self._wait_res(seq, stage="ready")  # driver at quiescent point
        t_ready = _now_us()

        dump_us = None
        dump_rc = None
        img_dir = os.path.join(self.img_root, label)
        if self.use_criu:
            # D6: full dump per checkpoint. Stock CRIU's incremental
            # restore resolves the parent dir's page images BY PID, so a
            # chain that spans the per-checkpoint template fork (a new pid
            # each generation) restores nothing — "No parent image found".
            # The paper's incremental chain is an async-path byte/latency
            # optimization; full dumps change restore semantics not at all,
            # and their bytes/latency are still measured and reported.
            prev = None
            if not self._d6_logged and self.ckpt_images:
                self._finding(
                    "D6", "cross-fork incremental CRIU chains unrestorable "
                    "with stock criu (per-pid page lookup); sim uses full "
                    "dumps — paper's incremental sizes stay paper-cited",
                    "measured", "first chained checkpoint")
                self._d6_logged = True
            done = {}

            def _dump():
                dump_rc_, dump_us_ = criu_worker.incremental_dump(
                    self.active_pid, img_dir, prev)
                done.update(rc=dump_rc_, us=dump_us_)

            th = threading.Thread(target=_dump, daemon=True)
            th.start()
            th.join()
            dump_rc, dump_us = done["rc"], done["us"]
            if dump_rc != 0:
                self._finding("A7", "criu dump failed", "measured",
                              f"label={label} rc={dump_rc}; checkpoint aborted "
                              f"before the fs transition")
                raise RuntimeError(f"criu dump failed rc={dump_rc}"
                                   f"{self._criu_logs(img_dir)}")
            if dump_us is not None and dump_us < 0:
                dump_us = -dump_us
                self._finding("D6", "incremental dump refused across fork; "
                              "fell back to full dump", "measured",
                              f"label={label}")
            self.ckpt_images[label] = img_dir
            # The fs switch runs AFTER the dump with the driver re-stopped.
            # Stock CRIU cannot look up an fd's mount once the mount is
            # detached, so the switch cannot overlap the dump the way the
            # paper's in-kernel ioctl does (layers stay referenced there).
            # The driver is parked on the go file, so the re-stop changes
            # nothing observable; it pins the pairing instant explicitly.
            os.kill(self.active_pid, signal.SIGSTOP)
            try:
                fs_us = self.backend.checkpoint(label)
            finally:
                os.kill(self.active_pid, signal.SIGCONT)
        else:
            fs_us = self.backend.checkpoint(label)
        # both halves captured -> release the driver's self-fork
        go = os.path.join(self.run_dir, "templates", f"ckpt-{label}.go")
        with open(go, "w") as fh:
            json.dump({"mode": "fork"}, fh)
        os.kill(self.active_pid, signal.SIGUSR1)
        res = self._wait_res(seq, stage="done")
        lat = _now_us() - t0
        # the fork child is the new active driver from here on
        self.active_pid = res["child_pid"]
        self.ckpt_pid[label] = dumped_pid
        # the template registration file is the source of truth for the pid
        tpl = _wait_new_file(os.path.join(
            self.run_dir, f"template-{label}.json"), t0_wall)
        tpl_pid = tpl["pid"]
        self._pool_insert(label, tpl_pid)
        self.ckpt_seq[label] = seq
        self._row(record, "checkpoint", lat, ok=True, extra={
            "dump_us": dump_us, "fs_switch_us": fs_us,
            "fork_us": res.get("t_fork_us"),
            "blocked_ready_us": t_ready - t0,
            "perceived_window_us": (dump_us or 0) + res.get("t_fork_us", 0),
        })
        return res

    def rollback(self, label, record=None):
        label = _sanitize(label)
        tpl = self.pool.get(label)
        path = "fast" if tpl else "slow"
        if path == "slow" and label not in self.ckpt_images:
            raise RuntimeError(f"no template and no dump images for {label}")
        t0 = _now_us()
        t0_wall = time.time()
        self._kill_active()
        t_killed = _now_us()
        fs_us = None
        warm = {}

        def _fs():
            nonlocal fs_us
            fs_us = self.backend.rollback(label)

        fsth = threading.Thread(target=_fs, daemon=True)
        fsth.start()
        if tpl:
            go = os.path.join(self.run_dir, "templates", f"{label}.go")
            for stale in (go, os.path.join(self.run_dir,
                                           f"restored-{label}.json")):
                try:
                    os.remove(stale)
                except FileNotFoundError:
                    pass
            with open(go, "w") as fh:
                json.dump({"mode": "restore"}, fh)
            os.kill(tpl["pid"], signal.SIGUSR1)
            tpl["used"] = self._tick()
            reg = _wait_new_file(os.path.join(
                self.run_dir, f"restored-{label}.json"), t0_wall)
            new_pid = reg["pid"]
            fsth.join()
        else:
            # Slow path: the fs switch must finish before criu restore —
            # concurrent mount/umount subprocess forks can steal the pid
            # that criu's fork-with-pid just claimed via ns_last_pid.
            fsth.join()
            new_pid = self._slow_restore(label, t0_wall)
        self.active_pid = new_pid
        lat = _now_us() - t0
        if self.active_pid and self.warm_cpu is not None:
            w = async_warm.AsyncWarm(self.active_pid, warm, cpu=self.warm_cpu)
            w.start()
            self._warm_threads.append((w, warm))
        self._row(record, "rollback", lat, ok=True, extra={
            "path": path, "fs_switch_us": fs_us, "kill_us": t_killed - t0,
            "warm": warm or None})
        return {"path": path, "latency_us": lat}

    def fanout(self, label, n, record=None):
        """Fork N children from the checkpoint's template (paper's
        Topology A): per-child private upper over the shared stack, one
        mailbox each. Returns child pids."""
        label = _sanitize(label)
        tpl = self.pool.get(label)
        if not tpl:
            raise RuntimeError("fanout requires a live template (slow path "
                               "not implemented for fanout; restore first)")
        t0 = _now_us()
        t0_wall = time.time()
        workspaces = [self.backend.fork_attach(label, f"{label}-{i}")
                      for i in range(n)]
        go = os.path.join(self.run_dir, "templates", f"{label}.go")
        try:
            os.remove(go)
        except FileNotFoundError:
            pass
        with open(go, "w") as fh:
            json.dump({"mode": "fanout", "n": n, "workspaces": workspaces}, fh)
        os.kill(tpl["pid"], signal.SIGUSR1)
        tpl["used"] = self._tick()
        pids = []
        for i in range(n):
            reg = _wait_new_file(os.path.join(
                self.run_dir, f"fanout-{label}-{i}.json"), t0_wall)
            pids.append(reg["pid"])
        lat = _now_us() - t0
        rss = sum(rss_bytes(p) for p in pids)
        self._row(record, "fork", lat, ok=True, extra={
            "n": n, "rss_sum_bytes": rss, "per_child": [
                {"pid": p, "rss": rss_bytes(p)} for p in pids]})
        return pids

    def reap_fanout(self, label, n):
        """End of a fanout window: kill children, drop their uppers."""
        label = _sanitize(label)
        for i in range(n):
            reg_path = os.path.join(self.run_dir, f"fanout-{label}-{i}.json")
            try:
                with open(reg_path) as fh:
                    pid = json.load(fh)["pid"]
                for p in subtree_pids(pid):
                    try:
                        os.kill(p, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                os.remove(reg_path)
            except (FileNotFoundError, json.JSONDecodeError):
                pass
            self.backend.fork_detach(f"{label}-{i}")

    # -------------------------------------------------------- slow path

    def _slow_restore(self, label, t0_wall):
        img = self.ckpt_images[label]
        reap_zombies()  # freed pids must be actually free for criu restore
        # the dump's root pid must be fully released (zombies pin pids)
        victim = self.ckpt_pid.get(label)
        if victim:
            deadline = time.monotonic() + 10
            while os.path.exists(f"/proc/{victim}") \
                    and time.monotonic() < deadline:
                reap_zombies()
                time.sleep(0.001)
        # the resumed driver waits on the checkpoint's fork go file
        go = os.path.join(self.run_dir, "templates", f"ckpt-{label}.go")
        if not os.path.exists(go):
            with open(go, "w") as fh:
                json.dump({"mode": "fork"}, fh)
        with open(os.path.join(self.run_dir, "criu-restored.flag"), "w") as fh:
            fh.write(label)
        for stale in os.listdir(self.run_dir):
            if stale == f"restored-{label}.json" or \
                    stale.startswith(("cmd-", "res-")):
                try:
                    os.remove(os.path.join(self.run_dir, stale))
                except FileNotFoundError:
                    pass
        rp, lp = criu_worker.lazy_restore(img)
        self._lazy_daemons += [p for p in (rp, lp) if p is not None]
        # success = the resumed driver re-running its checkpoint fork and
        # re-registering; failure = the restore companion dying early
        t_r = time.monotonic_ns()
        reg_path = os.path.join(self.run_dir, f"restored-{label}.json")
        tpl_path = os.path.join(self.run_dir, f"template-{label}.json")
        reg = tpl = None
        pre_tasks = self._task_list()
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            rc = rp.poll()
            if rc is not None and rc != 0:
                raise RuntimeError(
                    f"criu lazy restore died rc={rc}{self._criu_logs(img)}"
                    f"\n--- pre-restore tasks ---\n{pre_tasks}")
            try:
                if reg is None and os.stat(reg_path).st_mtime > t0_wall:
                    with open(reg_path) as fh:
                        reg = json.load(fh)
                if tpl is None and os.stat(tpl_path).st_mtime > t0_wall:
                    with open(tpl_path) as fh:
                        tpl = json.load(fh)
            except (FileNotFoundError, json.JSONDecodeError):
                pass
            if reg and tpl:
                break
            time.sleep(0.0005)
        if not (reg and tpl):
            raise RuntimeError(f"criu lazy restore timed out"
                               f"{self._criu_logs(img)}")
        try:
            os.remove(os.path.join(self.run_dir, "criu-restored.flag"))
        except FileNotFoundError:
            pass
        wall_us = (time.monotonic_ns() - t_r) // 1000
        self._pool_insert(label, tpl["pid"])
        self._row(None, "criu-eager-restore", wall_us, ok=True,
                  extra={"label": label, "restored_pid": reg["pid"]})
        return reg["pid"]

    @staticmethod
    def _task_list():
        tasks = []
        import glob
        for tid_dir in sorted(glob.glob("/proc/[0-9]*/task/[0-9]*")):
            try:
                with open(tid_dir + "/stat") as fh:
                    d = fh.read()
                comm = d.split("(")[1].split(")")[0]
                rest = d.rsplit(")", 1)[1].split()
                tasks.append(f"{tid_dir.split('/')[2]}/{tid_dir.split('/')[4]}"
                             f":{comm}:{rest[0]}:ppid{rest[1]}")
            except OSError:
                pass
        return " ".join(tasks)

    @staticmethod
    def _criu_logs(img):
        detail = ""
        for dirpath, _d, files in os.walk(img):
            for fn in files:
                if fn.endswith((".log", ".status")):
                    try:
                        with open(os.path.join(dirpath, fn)) as fh:
                            tail = "".join(fh.readlines()[-12:])
                        rel = os.path.relpath(os.path.join(dirpath, fn), img)
                        detail += f"\n--- {rel} tail ---\n{tail}"
                    except OSError:
                        pass
        return detail

    # -------------------------------------------------------- pool / kill

    def _tick(self):
        self._pool_tick += 1
        return self._pool_tick

    def _pool_insert(self, label, pid):
        if len(self.pool) >= self.tpl_max and label not in self.pool:
            victim = min(self.pool, key=lambda k: self.pool[k]["used"])
            self._evict(victim)
        self.pool[label] = {"pid": pid, "used": self._tick()}

    def _evict(self, label):
        ent = self.pool.pop(label, None)
        if not ent:
            return
        kill_and_wait([ent["pid"]])
        for suffix in (f"template-{label}.json", f"templates/{label}.go"):
            try:
                os.remove(os.path.join(self.run_dir, suffix))
            except FileNotFoundError:
                pass

    def _kill_active(self):
        if not self.active_pid:
            return
        tpl_pids = {e["pid"] for e in self.pool.values()}
        victims = [pid for pid in subtree_pids(self.active_pid)
                   if pid not in tpl_pids]
        kill_and_wait(victims)
        self.active_pid = None

    # ----------------------------------------------------------- helpers

    def _latest_images_before(self, label):
        return self.ckpt_images[max(self.ckpt_images, key=lambda k: self.ckpt_seq[k])] \
            if self.ckpt_images else None

    def check_frozen_layers(self):
        """D2 detector sweep over all checkpoints; returns violation count."""
        bad = 0
        for label in self.backend.snapshot_labels():
            for kind, rel in self.backend.check_frozen(label):
                bad += 1
                self._finding("D2", "frozen layer mutated after checkpoint",
                              "measured", f"{label}: {kind} {rel}")
        return bad

    def storage_bytes(self):
        return self.backend.storage_bytes()

    # ------------------------------------------------------------ output

    def _row(self, record, verb, latency_us, ok, extra=None):
        if record is None and verb not in ("criu-eager-restore",):
            return
        self.rows.append({
            "baseline": "deltabox-sim",
            "instance": (record or {}).get("instance", "component"),
            "shape": (record or {}).get("shape", "gate"),
            "step_idx": (record or {}).get("step_idx", -1),
            "verb": verb,
            "latency_us": int(latency_us),
            "store_bytes_after": self.storage_bytes() if record else -1,
            "rss_bytes_active": rss_bytes(self.active_pid) if self.active_pid else 0,
            "status": "ok" if ok else "failed",
            "extra": json.dumps(extra or {}),
        })

    def _finding(self, arm, claim, evidence, note):
        self.findings.append({"baseline": "deltabox-sim", "arm": arm,
                              "claim": claim, "evidence": evidence,
                              "note": note})

    def write_csvs(self, out_dir):
        os.makedirs(out_dir, exist_ok=True)
        cols = ["baseline", "instance", "shape", "step_idx", "verb",
                "latency_us", "store_bytes_after", "rss_bytes_active",
                "status", "extra"]
        with open(os.path.join(out_dir, "perop.csv"), "w") as fh:
            fh.write(",".join(cols) + "\n")
            for r in self.rows:
                fh.write(",".join(str(r[c]) for c in cols) + "\n")
        with open(os.path.join(out_dir, "findings.csv"), "w") as fh:
            fh.write("baseline,arm,claim,evidence,note\n")
            for f in self.findings:
                fh.write(",".join(str(f[c]) for c in
                                  ("baseline", "arm", "claim", "evidence", "note")) + "\n")
