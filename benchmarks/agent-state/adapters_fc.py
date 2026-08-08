# SPDX-License-Identifier: Apache-2.0
"""agentvfs-FC baseline adapter — our own machinery (Gate 9c/9d flow).

Per cell: nydusd serves an AgentVfs backend over the instance's RAFS pack;
a Firecracker guest boots root-on-layer and runs the replay driver with
the serial transport (ATVERB/GO lines on the console FIFO).

  checkpoint k: PATCH /vm Paused → PUT /snapshot/create (Full; DEVICE_STATE
                save commits the fs inside the snap) → PATCH /vm Resumed +
                GO → memsnap split (manifest recorded, with the fs root).
                Memory and fs are captured at one VMM stop — the pairing
                is structural, no glue (that is the point).
  rollback k:   POST /api/v2/agentvfs/rollback {root} on the live daemon
                (fs ref moves) → kill FC + daemon → fresh daemon on the
                same store + fresh FC → PUT /snapshot/load (File backend,
                eager) → GO with resume_step. The restored guest's driver
                jumps past the rollback annotation and replays.
  fork N:       v1 stamps cannot-express (eager children are the next
                iteration — 9c C4 flow).
"""
import json
import os
import re
import subprocess
import time
from pathlib import Path

FC = "/home/zzh/agentvfs-public/thirdparty/firecracker/build/cargo_target/debug/firecracker"
NYDUSD = "/home/zzh/agentvfs-public/target/debug/nydusd"
MEMSNAP = "/home/zzh/agentvfs-public/target/debug/memsnap"
STORE_DUMP = "/home/zzh/agentvfs-public/target/debug/store_dump"
FIX = Path("/mnt/disk/agentstate/fc-fixture")


def sh(cmd, check=True, **kw):
    return subprocess.run(cmd, check=check, **kw)


def sh_out(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw).stdout.strip()


class FcAgentvfsAdapter:
    name = "agentvfs-fc"

    def __init__(self, cfg):
        self.cfg = cfg
        self.iid = cfg["instance"]
        self.shape = cfg["shape"]
        self.run_dir = cfg["run_dir"]
        # short path: unix sockets cap at ~108 chars (SUN_LEN); the gate
        # scripts use /tmp for the same reason
        self.sandbox = Path(f"/mnt/disk/asfc/{os.getpid()}")
        self.ckpt_root = {}
        self.ckpt_snap = {}
        self.fc_proc = None
        self.nydusd_proc = None
        self.fifo_fd = None
        self.glog_off = 0

    # ---------------------------------------------------------- helpers
    def fc(self, method, path, body):
        r = subprocess.run(
            ["curl", "-sS", "--unix-socket", str(self.sandbox / "fc.sock"),
             "-X", method, "-H", "Content-Type: application/json",
             "--data-raw", json.dumps(body),
             f"http://localhost{path}"],
            capture_output=True, text=True)
        return r.stdout

    def api(self, method, path, body=None):
        cmd = ["curl", "-sS", "--unix-socket", str(self.sandbox / "api.sock"),
               "-X", method]
        if body is not None:
            cmd += ["-H", "Content-Type: application/json",
                    "-d", json.dumps(body)]
        r = subprocess.run(cmd + [f"http://localhost{path}"],
                           capture_output=True, text=True)
        return r.stdout

    def _write_cfg(self):
        cfg = {
            "version": 2,
            "backend": {"type": "localfs",
                        "localfs": {"dir": str(self.fixture / "blobs")}},
            "cache": {"type": "blobcache", "compressed": False,
                      "validate": False,
                      "filecache": {"work_dir": str(self.sandbox / "cache")}},
            "rafs": {"mode": "direct", "validate": False,
                     "enable_xattr": True},
            "agentvfs": {"store": str(self.sandbox / "store"),
                         "branch": "main",
                         "entry_timeout_secs": 1.0,
                         "attr_timeout_secs": 1.0},
        }
        (self.sandbox / "cfg.json").write_text(json.dumps(cfg))

    def _start_nydusd(self):
        self.nydusd_proc = subprocess.Popen(
            [NYDUSD, "virtiofs",
             "--sock", str(self.sandbox / "vhost.sock"),
             "--rlimit-nofile", "0",
             "--apisock", str(self.sandbox / "api.sock"),
             "--log-file", str(self.sandbox / "nydusd.log"),
             "--config", str(self.sandbox / "cfg.json"),
             "--bootstrap", str(self.fixture / "boot.rafs")],
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL)
        deadline = time.time() + 30
        while time.time() < deadline:
            if (self.sandbox / "vhost.sock").exists() and \
               (self.sandbox / "api.sock").exists():
                return
            time.sleep(0.2)
        raise RuntimeError("nydusd sockets never appeared — see nydusd.log")

    def _start_fc(self):
        glog = open(self.sandbox / "guest.log", "ab", buffering=0)
        fclog = open(self.sandbox / "fc.log", "ab", buffering=0)
        self.fc_proc = subprocess.Popen(
            [FC, "--api-sock", "fc.sock", "--id", f"agentstate-{os.getpid()}"],
            cwd=self.sandbox, stdin=self.fifo_fd, stdout=glog, stderr=fclog)
        deadline = time.time() + 30
        while time.time() < deadline:
            if (self.sandbox / "fc.sock").exists():
                return
            time.sleep(0.2)
        raise RuntimeError("fc.sock never appeared — see fc.log")

    def _kill_vms(self):
        for p in (self.fc_proc, self.nydusd_proc):
            if p and p.poll() is None:
                p.kill()
        for f in ("vhost.sock", "api.sock", "fc.sock"):
            try:
                (self.sandbox / f).unlink()
            except FileNotFoundError:
                pass

    def _glog_tail(self, marker, timeout=600):
        deadline = time.time() + timeout
        while time.time() < deadline:
            try:
                text = (self.sandbox / "guest.log").read_text(errors="replace")
            except FileNotFoundError:
                text = ""
            if marker in text:
                return text
            time.sleep(0.2)
        raise TimeoutError(f"guest marker {marker!r} never appeared")

    # ---------------------------------------------------------- harness API
    def prepare(self):
        self.fixture = FIX / self.iid
        if not (self.fixture / "boot.rafs").exists():
            sh(["bash", str(Path(__file__).parent / "fc_fixture.sh"), self.iid])
        self.sandbox.mkdir(parents=True, exist_ok=True)
        self._write_cfg()
        self._start_nydusd()
        fifo = self.sandbox / "fifo"
        if fifo.exists():
            fifo.unlink()
        os.mkfifo(fifo)
        self.fifo_fd = os.open(fifo, os.O_RDWR | os.O_NONBLOCK)
        self._start_fc()
        self.fc("PUT", "/machine-config",
                {"vcpu_count": 2, "mem_size_mib": 2048})
        self.fc("PUT", "/boot-source", {
            "kernel_image_path": str(FIX / "vmlinuz"),
            "initrd_path": str(FIX / "irfs.cpio.gz"),
            "boot_args": f"console=ttyS0 reboot=k panic=1 pci=off asshape={self.shape}"})
        self.fc("PUT", "/fs/agentvfs",
                {"fs_id": "agentvfs", "socket": "vhost.sock", "tag": "agentvfs"})
        self.fc("PUT", "/actions", {"action_type": "InstanceStart"})
        self._glog_tail("ASRUN_BOOT", timeout=180)

    def verb_events(self, stop):
        """Tail guest.log for ATVERB lines (serial transport)."""
        pat = re.compile(r"^ATVERB (\d+) (\w+) (\{.*\})\s*$", re.M)
        while not stop.is_set():
            try:
                text = (self.sandbox / "guest.log").read_text(errors="replace")
            except FileNotFoundError:
                text = ""
            for m in pat.finditer(text, self.glog_off):
                self.glog_off = m.end()
                payload = json.loads(m.group(3))
                payload["seq"] = int(m.group(1))
                payload["verb"] = m.group(2)
                yield payload
            time.sleep(0.1)

    def respond(self, req, ok, extra=None):
        if req["verb"] == "rollback":
            return  # at_verb responds after the restore, with resume_step
        line = f"GO {req['seq']} -\n".encode()
        os.write(self.fifo_fd, line)

    def start_driver(self):
        pass  # guest boots straight into the driver (guest-init.sh)

    def at_verb(self, verb, extra):
        if verb == "checkpoint":
            return self._checkpoint(extra["label"], extra["seq"])
        if verb == "rollback":
            return self._rollback(extra["label"], extra)
        if verb == "fork":
            return self._fork(extra)
        return {"verb": verb, "latency_us": 0, "status": "failed",
                "note": f"unknown verb {verb}"}

    def wait_done(self):
        t0 = time.time()
        while True:
            if time.time() - t0 > 3600:
                raise TimeoutError("guest never finished")
            try:
                text = (self.sandbox / "guest.log").read_text(errors="replace")
            except FileNotFoundError:
                text = ""
            if "ASRUN_DONE" in text:
                # land the in-guest logs alongside the other adapters
                m = re.search(r"ASRUN_LOG_BEGIN\n(.*?)ASRUN_LOG_END",
                              text, re.S)
                if m:
                    (self.run_dir / "run").mkdir(exist_ok=True)
                    (self.run_dir / "run" / "steps-log.csv").write_text(m.group(1))
                m = re.search(r"ASRUN_EXECLOG_BEGIN\n(.*?)ASRUN_EXECLOG_END",
                              text, re.S)
                if m:
                    (self.run_dir / "run").mkdir(exist_ok=True)
                    (self.run_dir / "run" / "exec.log").write_text(m.group(1))
                return
            if self.fc_proc and self.fc_proc.poll() is not None and "reboot" not in text:
                tail = text[-2000:]
                raise RuntimeError(f"FC exited early, guest.log tail:\n{tail}")
            time.sleep(1)

    def teardown(self):
        self._kill_vms()
        if self.fifo_fd is not None:
            os.close(self.fifo_fd)
            self.fifo_fd = None
        # logs land in the run dir for forensics; the sandbox itself goes
        import shutil
        for f in ("guest.log", "nydusd.log", "fc.log", "cfg.json"):
            src = self.sandbox / f
            if src.exists():
                try:
                    shutil.copy2(src, self.run_dir / "run" / f)
                except OSError:
                    pass
        from adapters_git import collect_coverage_probes
        collect_coverage_probes(self.run_dir)
        shutil.rmtree(self.sandbox, ignore_errors=True)

    # ---------------------------------------------------------- verbs
    def _checkpoint(self, label, seq):
        t0 = time.perf_counter()
        self.fc("PATCH", "/vm", {"state": "Paused"})
        t1 = time.perf_counter()
        self.fc("PUT", "/snapshot/create", {
            "snapshot_path": str(self.sandbox / f"snap-{label}.vmstate"),
            "mem_file_path": str(self.sandbox / f"snap-{label}.mem"),
            "snapshot_type": "Full"})
        t_snap = (time.perf_counter() - t1) * 1e6
        self.fc("PATCH", "/vm", {"state": "Resumed"})
        self.ckpt_seq = getattr(self, "ckpt_seq", {})
        self.ckpt_seq[label] = seq
        self.last_ckpt = label
        # fs root comes from the committed store (DEVICE_STATE save commits)
        fs_root = sh_out([STORE_DUMP, str(self.sandbox / "store"), "--list"])
        fs_root = re.sub(r"^branch=main root=", "", fs_root.splitlines()[0])
        t2 = time.perf_counter()
        manifest = sh_out([MEMSNAP, "split", "--firecracker",
                           "--mem-file", str(self.sandbox / f"snap-{label}.mem"),
                           "--vmstate", str(self.sandbox / f"snap-{label}.vmstate"),
                           "--store", str(self.sandbox / "store"),
                           "--fs-root", fs_root])
        t_split = (time.perf_counter() - t2) * 1e6
        self.ckpt_root[label] = fs_root
        self.ckpt_snap[label] = (self.sandbox / f"snap-{label}.vmstate",
                                 self.sandbox / f"snap-{label}.mem")
        store_bytes = int(sh_out(["du", "-sb", str(self.sandbox / "store")]).split()[0])
        m = {
            "verb": "checkpoint", "label": label,
            "latency_us": int(t_snap),
            "dump_us": int(t_split), "fs_us": int((t1 - t0) * 1e6),
            "status": "ok", "fs_root": fs_root, "manifest": manifest.strip(),
            "store_bytes_delta": store_bytes,
        }
        return m

    def _rollback(self, label, extra):
        root = self.ckpt_root[label]
        vmstate, mem = self.ckpt_snap[label]
        t0 = time.perf_counter()
        resp = self.api("POST", "/api/v2/agentvfs/rollback", {"root": root})
        t_fs = (time.perf_counter() - t0) * 1e6
        t1 = time.perf_counter()
        self._kill_vms()
        self._start_nydusd()
        self._start_fc()
        t2 = time.perf_counter()
        load_resp = self.fc("PUT", "/snapshot/load", {
            "snapshot_path": str(vmstate),
            "mem_backend": {"backend_path": str(mem), "backend_type": "File"},
            "resume_vm": True})
        t_load = (time.perf_counter() - t2) * 1e6
        resume = extra.get("resume_step")
        # the restored driver is parked at the CHECKPOINT's wait (snapshot
        # state), not the rollback verb's — respond to the checkpoint's seq
        seq_k = self.ckpt_seq[label]
        self._restore_n = getattr(self, "_restore_n", 0) + 1
        os.write(self.fifo_fd,
                 f"GO {seq_k} {resume if resume is not None else '-'}"
                 f" lin:restore{self._restore_n}\n".encode())
        m = {
            "verb": "rollback", "label": label,
            "latency_us": int((time.perf_counter() - t0) * 1e6),
            "fs_us": int(t_fs), "respawn_us": int((t2 - t1) * 1e6),
            "load_us": int(t_load),
            "status": "ok", "rollback_resp": resp[:200],
            "store_bytes_delta": 0, "rss_bytes_delta": 0,
        }
        return m

    # ---------------------------------------------------------- fork
    def _fork(self, extra):
        """Eager children from the last checkpoint's snapshot (9c C4
        flow): per child — store layered on parent_store, own daemon+FC,
        snapshot/load File backend, GO with fork:len. Children replay the
        suffix in fork-mode and are discarded after measurement.

        Latency note: BLOCKS until all children finish the suffix (the
        parent's GO goes out after) — the reference semantics the other
        VM arm (agentenv-fc) was aligned to; CRIU arms measure setup only
        and report children_done_us separately."""
        n = extra["n"]
        label = extra["label"]
        parent_ckpt = self.last_ckpt
        vmstate, mem = self.ckpt_snap[parent_ckpt]
        suffix = self.run_dir / f"fork-{label}-suffix.jsonl"
        fork_len = (len(suffix.read_text().splitlines()) if suffix.exists()
                    else 12)
        t0 = time.perf_counter()
        children = []
        try:
            for i in range(1, n + 1):
                cdir = self.sandbox / f"{label}-c{i}"
                cdir.mkdir(parents=True)
                cfg = {
                    "version": 2,
                    "backend": {"type": "localfs",
                                "localfs": {"dir": str(self.fixture / "blobs")}},
                    "cache": {"type": "blobcache", "compressed": False,
                              "validate": False,
                              "filecache": {"work_dir": str(cdir / "cache")}},
                    "rafs": {"mode": "direct", "validate": False,
                             "enable_xattr": True},
                    "agentvfs": {"store": str(cdir / "store"),
                                 "branch": "main",
                                 "entry_timeout_secs": 1.0,
                                 "attr_timeout_secs": 1.0,
                                 "parent_store": str(self.sandbox / "store")},
                }
                (cdir / "cfg.json").write_text(json.dumps(cfg))
                np = subprocess.Popen(
                    [NYDUSD, "virtiofs",
                     "--sock", str(cdir / "vhost.sock"),
                     "--rlimit-nofile", "0",
                     "--apisock", str(cdir / "api.sock"),
                     "--log-file", str(cdir / "nydusd.log"),
                     "--config", str(cdir / "cfg.json"),
                     "--bootstrap", str(self.fixture / "boot.rafs")],
                    stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL)
                deadline = time.time() + 30
                while not (cdir / "vhost.sock").exists():
                    if time.time() > deadline:
                        raise RuntimeError(f"child {i} nydusd never ready")
                    time.sleep(0.2)
                fifo = cdir / "fifo"
                os.mkfifo(fifo)
                ffd = os.open(fifo, os.O_RDWR | os.O_NONBLOCK)
                glog = open(cdir / "guest.log", "ab", buffering=0)
                fp = subprocess.Popen(
                    [FC, "--api-sock", "fc.sock",
                     "--id", f"agentstate-c{i}-{os.getpid()}"],
                    cwd=cdir, stdin=ffd, stdout=glog,
                    stderr=subprocess.DEVNULL)
                deadline = time.time() + 30
                while not (cdir / "fc.sock").exists():
                    if time.time() > deadline:
                        raise RuntimeError(f"child {i} fc never ready")
                    time.sleep(0.2)
                tL = time.perf_counter()
                lr = subprocess.run(
                    ["curl", "-sS", "--unix-socket", str(cdir / "fc.sock"),
                     "-X", "PUT", "-H", "Content-Type: application/json",
                     "--data-raw", json.dumps({
                         "snapshot_path": str(vmstate),
                         "mem_backend": {"backend_path": str(mem),
                                         "backend_type": "File"},
                         "resume_vm": True}),
                     "http://localhost/snapshot/load"],
                    capture_output=True, text=True)
                load_us = int((time.perf_counter() - tL) * 1e6)
                children.append({"idx": i, "dir": cdir, "fifo_fd": ffd,
                                 "fc": fp, "nydusd": np, "load_us": load_us,
                                 "load_resp": lr.stdout[:200]})
            for c in children:
                # children restore from the parent CHECKPOINT's snapshot —
                # they wait at that checkpoint's seq, and must resume AFTER
                # the fork verb or they re-post it and park forever
                seq_k = self.ckpt_seq[parent_ckpt]
                os.write(c["fifo_fd"],
                         f"GO {seq_k} {extra['pc'] + 1} fork:{fork_len}\n".encode())
            done_deadline = time.time() + 600
            per_child = []
            for c in children:
                text = ""
                while time.time() < done_deadline:
                    try:
                        text = (c["dir"] / "guest.log").read_text(errors="replace")
                    except FileNotFoundError:
                        text = ""
                    if "ASRUN_DONE" in text or "CHILD_DONE" in text:
                        break
                    time.sleep(0.5)
                done_at = time.perf_counter()
                store_bytes = int(sh_out(["du", "-sb", str(c["dir"] / "store")]).split()[0]) \
                    if (c["dir"] / "store").exists() else 0
                per_child.append({
                    "idx": c["idx"], "load_us": c["load_us"],
                    "done_us": int((done_at - t0) * 1e6),
                    "store_bytes": store_bytes,
                    "done": "ASRUN_DONE" in text or "CHILD_DONE" in text,
                })
        finally:
            for c in children:
                for p in (c["fc"], c["nydusd"]):
                    if p and p.poll() is None:
                        p.kill()
                try:
                    os.close(c["fifo_fd"])
                except OSError:
                    pass
                import shutil as _shutil
                # preserve child logs for forensics before removing the dir
                glog = c["dir"] / "guest.log"
                if glog.exists():
                    try:
                        _shutil.copy2(glog, self.run_dir / "run"
                                      / f"guest-{label}-c{c['idx']}.log")
                    except OSError:
                        pass
                _shutil.rmtree(c["dir"], ignore_errors=True)
        return {
            "verb": "fork", "label": label, "n": n,
            "latency_us": int((time.perf_counter() - t0) * 1e6),
            "status": "ok" if all(c["done"] for c in per_child) else "failed",
            "children": per_child,
            "store_bytes_delta": sum(c["store_bytes"] for c in per_child),
            "rss_bytes_delta": 0,
        }
