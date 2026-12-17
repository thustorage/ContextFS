#!/usr/bin/env python3
"""Runtime-backed Firecracker adapter for the agent-state harness (Phase 2).

Opt-in via AGENTSTATE_RUNTIME_ADAPTER=1 in harness.py (gate51 only). Every
lifecycle and memory operation is delegated to the real `agentvfs-sandbox`
UDS control service in `live_deferred` mode:

  prepare          start `agentvfs-sandbox serve --backend fc` over a 0600
                   UDS socket; create + start one sandbox with a parentless
                   `capture=live_deferred`, `land=deferred`, `dirty=union`,
                   `prefault=required`, `root_guard=swap_clean` config
  verb checkpoint  runtime checkpoint request (root then parented Diffs; the
                   Runtime runs the bounded live-deferred transaction and
                   publishes a landed manifest/commit)
  verb rollback    runtime restore request to the checkpoint's exact
                   commit+manifest (dual-UFFD), then the host serial resume
                   GO for the restored guest driver
  teardown         runtime stop request, UDS server shutdown, logs/probes

No legacy file capture, `_baseline_full`, `--mem-file`, eager memsnap split,
or Python memory lifecycle is called here. The guest workload, replay
driver, probes, perop.csv, rc validation and fixture RAFS are the existing
agent-state harness pieces; the Runtime cell's RAFS copy only adds the
Runtime guest-ready marker (`FC1_GUEST_READY`) to guest-init.sh.
"""
import json
import os
import pathlib
import re
import shutil
import signal
import socket
import subprocess
import time
from pathlib import Path

from adapters_fc import (FcAgentvfsAdapter, FC, NYDUSD, MEMSNAP, FIX,
                         sh, sh_out)
from adapters_git import (collect_coverage_probes, cumulative_enabled,
                          cumulative_store_root, du_bytes,
                          wait_done_timeout_s)

PROTOCOL_VERSION = 1
ATVERB_RE = re.compile(r"^ATVERB (\d+) (\w+) (\{.*\})\s*$", re.M)


def _runtime_request(sock_path, op_id, sandbox_id, generation, body,
                     timeout=600.0):
    request = {
        "protocol_version": PROTOCOL_VERSION,
        "op_id": op_id,
        "sandbox": {"sandbox_id": sandbox_id, "generation": generation},
        "body": body,
    }
    line = (json.dumps(request, separators=(",", ":")) + "\n").encode()
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(timeout)
    try:
        sock.connect(str(sock_path))
        sock.sendall(line)
        chunks = []
        while True:
            chunk = sock.recv(65536)
            if not chunk:
                break
            chunks.append(chunk)
            if b"\n" in chunk:
                break
    finally:
        sock.close()
    raw = b"".join(chunks).decode("utf-8", "replace").strip()
    if not raw:
        raise RuntimeError(f"runtime returned empty response for {op_id}")
    response = json.loads(raw.splitlines()[0])
    return request, response


def _wait_for(pred, timeout, interval=0.05):
    deadline = time.monotonic() + timeout
    while True:
        value = pred()
        if value:
            return value
        if time.monotonic() >= deadline:
            return None
        time.sleep(interval)


class RuntimeFcAdapter(FcAgentvfsAdapter):
    """agentvfs-fc cell whose lifecycle and memory transactions run in the
    Rust `agentvfs-sandbox` Runtime (live_deferred), not the legacy Python
    Firecracker/memsnap orchestration."""

    name = "agentvfs-fc"

    def __init__(self, cfg):
        super().__init__(cfg)
        base = os.environ.get("AGENTVFS_RUNTIME_SANDBOX_BASE") or \
            os.environ.get("AGENTVFS_FC_SANDBOX_BASE") or "/mnt/disk/p2t/rt"
        self.cell = Path(base) / str(os.getpid())
        self.sandbox = self.cell / "sb"
        self.act = self.sandbox
        self._sdir = self.cell / "s"
        self._state_dir = self.cell / "state"
        self._rt_sock = self.cell / "rt.sock"
        self._store = self.cell / "store"
        self._cache = self.cell / "cache"
        self._server = None
        self._server_log = None
        self._created = False
        self._sandbox_id = f"as-{os.getpid()}-{self.shape}"
        self._generation = 1
        self._op_seq = 0
        self._ckpt_refs = {}
        self._ckpt_seq = {}
        self._ckpt_order = []
        self._restore_n = 0
        self.fc_proc = None  # parent wait_done reads this as the liveness probe
        self.fifo_fd = None
        self.glog_off = 0
        self._runtime_requests = []
        self.pool_size = 0
        self.pending_land = None
        self.pending_mem_land = None
        self._writes_go = True

    # ------------------------------------------------------------- helpers
    def _fixture_root(self):
        base = os.environ.get("AGENTVFS_RUNTIME_FC_FIXTURE")
        if base:
            p = Path(base)
            if (p / self.iid).is_dir():
                return p / self.iid
            if (p / "boot.rafs").is_file():
                return p
        return FIX / self.iid

    def _kernel_path(self):
        env = os.environ.get("AGENTVFS_RUNTIME_FC_KERNEL") or \
            os.environ.get("AGENTVFS_FC_KERNEL")
        if env:
            return Path(env)
        fix = self._fixture_root().parent
        return fix / "vmlinuz"

    def _initrd_path(self):
        env = os.environ.get("AGENTVFS_RUNTIME_FC_INITRD") or \
            os.environ.get("AGENTVFS_FC_INITRD")
        if env:
            return Path(env)
        fix = self._fixture_root().parent
        return fix / "irfs.cpio.gz"

    def _sandbox_bin(self):
        for key in ("AGENTVFS_RUNTIME_SANDBOX_BIN", "AGENTVFS_SANDBOX_BIN"):
            v = os.environ.get(key)
            if v:
                return v
        raise RuntimeError("AGENTVFS_RUNTIME_SANDBOX_BIN is not set")

    def _nydusd_bin(self):
        for key in ("AGENTVFS_RUNTIME_NYDUSD_BIN", "AGENTVFS_NYDUSD_BIN"):
            v = os.environ.get(key)
            if v:
                return v
        return NYDUSD

    def _fc_bin(self):
        for key in ("AGENTVFS_RUNTIME_FC_BIN", "AGENTVFS_FC_BIN"):
            v = os.environ.get(key)
            if v:
                return v
        return FC

    def _memsnap_bin(self):
        for key in ("AGENTVFS_RUNTIME_MEMSNAP_BIN", "AGENTVFS_MEMSNAP_BIN"):
            v = os.environ.get(key)
            if v:
                return v
        return MEMSNAP

    def _store_path(self):
        if cumulative_enabled():
            p = cumulative_store_root() / self.name / "store"
            p.mkdir(parents=True, exist_ok=True)
            return p
        return self._store

    def _next_op(self, prefix):
        self._op_seq += 1
        return f"{prefix}-{self._op_seq}"

    def _record(self, request, response):
        self._runtime_requests.append({"request": request, "response": response})
        try:
            (self.run_dir / "run" / "runtime-requests.jsonl").write_text(
                "\n".join(json.dumps(r, sort_keys=True)
                          for r in self._runtime_requests) + "\n")
        except OSError:
            pass

    def _request(self, op_id, body, timeout=600.0):
        req, resp = _runtime_request(
            self._rt_sock, op_id, self._sandbox_id, self._generation,
            body, timeout=timeout)
        self._record(req, resp)
        return req, resp

    def _require_ok(self, resp, what):
        if resp.get("status") != "ok":
            raise RuntimeError(f"{what} failed: {json.dumps(resp)[:1200]}")
        return resp.get("receipt", {})

    def _config(self):
        fixture = self._fixture_root()
        boot = fixture / "boot.rafs"
        blobs = fixture / "blobs"
        kernel = self._kernel_path()
        initrd = self._initrd_path()
        for label, path in (("fixture boot.rafs", boot),
                            ("fixture blobs", blobs),
                            ("guest kernel", kernel),
                            ("guest initrd", initrd)):
            if not path.exists():
                raise RuntimeError(f"runtime fixture missing {label}: {path}")
        boot_args = (
            "console=ttyS0 reboot=k panic=1 pci=off "
            f"asshape={self.shape}"
            + ("" if os.environ.get("AGENTVFS_FC_PREFAULT", "1")
               not in ("0", "false", "off") else " asprefault=0")
        )
        config = {
            "sandbox_dir": str(self.sandbox),
            "store": str(self._store_path()),
            "branch": "main",
            "bootstrap": str(boot),
            "nydusd": {
                "binary": str(self._nydusd_bin()),
                "request_queues": 1,
                "entry_timeout_ms": 1000,
                "attr_timeout_ms": 1000,
                "blobs_dir": str(blobs),
                "cache_dir": str(self._cache),
            },
            "vmm": "firecracker",
            "firecracker": {
                "binary": str(self._fc_bin()),
                "kernel_image": str(kernel),
                "initrd": str(initrd),
                "vcpu_count": 2,
                "mem_size_mib": int(os.environ.get(
                    "AGENTVFS_RUNTIME_FC_MEM_MIB", "4096")),
                "boot_args": boot_args,
            },
            "mem": {
                "capture": "live_deferred",
                "land": "deferred",
                "dirty": "union",
                "prefault": "required",
                "root_guard": "swap_clean",
                "sparse": True,
                "flatten_every": 16,
            },
            "socket_dir": str(self._sdir),
            "agentvfs": {},
            "pool": {"fc_warm": 0},
            "timeouts": {
                "ready_ms": 60000,
                "quiesce_ms": 60000,
                "land_ms": 180000,
                "operation_ms": 300000,
            },
            "kill_escalation": {"term_grace_ms": 3000,
                                "kill_grace_ms": 3000},
        }
        return config

    def _start_server(self):
        self._server_log = open(self.run_dir / "run" / "runtime-server.log", "wb")
        sandbox_bin = self._sandbox_bin()
        env = dict(os.environ)
        env["AGENTVFS_MEMSNAP_BIN"] = self._memsnap_bin()
        cmd = [
            sandbox_bin, "serve",
            "--socket", str(self._rt_sock),
            "--state-dir", str(self._state_dir),
            "--workers", "4",
            "--backend", "fc",
        ]
        self._server = subprocess.Popen(
            cmd, stdin=subprocess.DEVNULL, stdout=self._server_log,
            stderr=subprocess.STDOUT, env=env, start_new_session=True)
        self.fc_proc = self._server

        def sock_ready():
            if self._server.poll() is not None:
                return "exited"
            try:
                st = os.stat(self._rt_sock)
            except OSError:
                return None
            if (st.st_mode & 0o170000) != 0o140000:
                return None
            return True

        ok = _wait_for(sock_ready, 10.0, 0.02)
        if ok != True:
            detail = ""
            try:
                detail = (self.run_dir / "run" / "runtime-server.log").read_text(
                    errors="replace")[-2000:]
            except OSError:
                pass
            raise RuntimeError(
                f"runtime server failed to bind {self._rt_sock}: "
                f"rc={self._server.poll()} {detail}")

    # --------------------------------------------------------- harness API
    def prepare(self):
        t0 = time.perf_counter()
        if self.run_dir.joinpath("run").exists():
            (self.run_dir / "run").mkdir(parents=True, exist_ok=True)
        if not os.access("/dev/userfaultfd", os.R_OK | os.W_OK):
            raise RuntimeError("/dev/userfaultfd not accessible")
        if self.cell.exists():
            shutil.rmtree(self.cell, ignore_errors=True)
        for d in (self.sandbox, self._sdir, self._state_dir, self._cache):
            d.mkdir(parents=True, exist_ok=True)
        self._store_path()
        config = self._config()
        (self.run_dir / "run" / "runtime-config.json").write_text(
            json.dumps(config, indent=1) + "\n")
        self._start_server()
        _, resp = self._request(
            self._next_op("gate14-create"),
            {"kind": "create", "config": config})
        receipt = self._require_ok(resp, "runtime create")
        self._created = True
        if receipt.get("state") != "preparing":
            raise RuntimeError(f"unexpected create state: {receipt}")
        _, resp = self._request(self._next_op("gate14-start"),
                                {"kind": "start"})
        receipt = self._require_ok(resp, "runtime start")
        if receipt.get("state") != "running":
            raise RuntimeError(f"unexpected start state: {receipt}")
        self.glog_off = 0
        self.prepare_s = time.perf_counter() - t0

    def _write_go(self, seq, resume, lineage=None, timeout=15.0):
        fifo = self.sandbox / "fifo"
        line = f"GO {seq} {resume if resume is not None else '-'}"
        if lineage:
            line += f" lin:{lineage}"
        payload = (line + "\n").encode()

        def fifo_ready():
            return fifo.exists() and fifo.is_fifo()

        if not _wait_for(fifo_ready, timeout, 0.02):
            raise RuntimeError(f"guest fifo missing: {fifo}")
        deadline = time.monotonic() + timeout
        last_error = None
        while time.monotonic() < deadline:
            try:
                fd = os.open(str(fifo), os.O_WRONLY | os.O_NONBLOCK)
            except OSError as exc:
                last_error = exc
                time.sleep(0.02)
                continue
            try:
                written = 0
                while written < len(payload):
                    try:
                        written += os.write(fd, payload[written:])
                    except BlockingIOError:
                        if time.monotonic() >= deadline:
                            raise RuntimeError(f"guest fifo blocked writing {line!r}")
                        time.sleep(0.01)
            finally:
                os.close(fd)
            return
        raise RuntimeError(f"guest fifo open failed: {last_error}")

    def start_driver(self):
        pass  # guest-init runs replay_driver after the Runtime boot

    def verb_events(self, stop):
        """Tail guest.log for ATVERB lines; tolerate the guest.log truncation
        performed by the Runtime's restore FC spawn."""
        while not stop.is_set():
            try:
                text = (self.sandbox / "guest.log").read_text(errors="replace")
            except FileNotFoundError:
                text = ""
            if len(text) < self.glog_off:
                self.glog_off = 0
            for m in ATVERB_RE.finditer(text, self.glog_off):
                self.glog_off = m.end()
                payload = json.loads(m.group(3))
                payload["seq"] = int(m.group(1))
                payload["verb"] = m.group(2)
                yield payload
            time.sleep(0.05)

    def respond(self, req, ok, extra=None):
        if req["verb"] == "rollback" and ok:
            return
        self._write_go(req["seq"], "-")

    def post_verb(self, req, m):
        return None

    def at_verb(self, verb, extra):
        if verb == "checkpoint":
            return self._runtime_checkpoint(extra)
        if verb == "rollback":
            return self._runtime_restore(extra)
        if verb == "fork":
            return {"verb": "fork", "latency_us": 0, "status": "failed",
                    "note": "fork is Phase 3 (not implemented in Phase 2 Runtime)"}
        return {"verb": verb, "latency_us": 0, "status": "failed",
                "note": f"unknown verb {verb}"}

    def _runtime_checkpoint(self, extra):
        label = extra["label"]
        seq = extra.get("seq")
        before = du_bytes(self._store_path()) if cumulative_enabled() else 0
        t0 = time.perf_counter()
        op_id = f"gate14-ckpt-{label}-{seq}-{os.getpid()}"
        _, resp = self._request(op_id, {"kind": "checkpoint"})
        receipt = self._require_ok(resp, "runtime checkpoint")
        latency_us = int((time.perf_counter() - t0) * 1e6)
        after = du_bytes(self._store_path()) if cumulative_enabled() else 0
        if receipt.get("kind") != "checkpoint":
            raise RuntimeError(f"unexpected checkpoint receipt kind: {receipt}")
        if receipt.get("state") != "captured_landed":
            raise RuntimeError(f"checkpoint not landed: {receipt}")
        if receipt.get("watermark") != "published":
            raise RuntimeError(f"checkpoint not published: {receipt}")
        commit = receipt.get("commit")
        manifest = receipt.get("manifest")
        depth = receipt.get("manifest_depth")
        tree = receipt.get("tree_root")
        if not (isinstance(commit, str) and len(commit) == 64 and
                isinstance(manifest, str) and len(manifest) == 64 and
                isinstance(tree, str) and len(tree) == 64 and
                isinstance(depth, int) and depth >= 0):
            raise RuntimeError(f"checkpoint identity missing: {receipt}")
        if receipt.get("runtime_snapshot_ref") != manifest:
            raise RuntimeError(f"runtime_snapshot_ref != manifest: {receipt}")
        if not receipt.get("runtime_compat"):
            raise RuntimeError(f"runtime_compat missing: {receipt}")
        root = not self._ckpt_order
        if root and depth != 0:
            raise RuntimeError(f"fresh root checkpoint must be depth 0: {receipt}")
        tm = receipt.get("timings", {})
        for field in ("pause_us", "prepare_fs_us", "capture_us",
                      "resume_us", "land_us", "publish_us", "total_us"):
            if not isinstance(tm.get(field), (int, float)) or tm[field] <= 0:
                raise RuntimeError(f"checkpoint timing {field} missing: {tm}")
        self._ckpt_refs[label] = {
            "commit": commit, "manifest": manifest,
            "manifest_depth": depth, "tree_root": tree,
            "generation": self._generation,
        }
        self._ckpt_seq[label] = seq
        if label not in self._ckpt_order:
            self._ckpt_order.append(label)
        m = {
            "verb": "checkpoint", "label": label, "status": "ok",
            "latency_us": latency_us, "rss_bytes_delta": 0,
            "store_bytes_delta": max(0, after - before),
            "manifest": manifest, "commit": commit, "tree_root": tree,
            "manifest_depth": depth, "root": root,
            "lineage_advanced": bool(receipt.get("lineage_advanced")),
            "runtime_live_deferred": True, "timings": tm,
            "watermark": receipt.get("watermark"),
        }
        return m

    def _runtime_restore(self, extra):
        label = extra["label"]
        seq = extra.get("seq")
        if label not in self._ckpt_refs:
            raise RuntimeError(f"rollback target {label} has no Runtime checkpoint")
        ref = self._ckpt_refs[label]
        self._restore_n += 1
        restore_n = self._restore_n
        run_dir = self.run_dir / "run"
        run_dir.mkdir(parents=True, exist_ok=True)
        glog = self.sandbox / "guest.log"
        if glog.exists():
            shutil.copy2(glog, run_dir / f"guest-restore{restore_n}-pre.log")
        t0 = time.perf_counter()
        op_id = f"gate14-restore-{label}-{seq}-{os.getpid()}-{restore_n}"
        _, resp = self._request(op_id, {
            "kind": "restore",
            "target": {
                "commit": ref["commit"],
                "manifest": ref["manifest"],
                "generation": ref["generation"],
            },
        })
        receipt = self._require_ok(resp, "runtime restore")
        tm = receipt.get("timings", {})
        if receipt.get("kind") != "restore":
            raise RuntimeError(f"unexpected restore receipt: {receipt}")
        if receipt.get("state") != "running" or \
                receipt.get("target_commit") != ref["commit"] or \
                receipt.get("target_manifest") != ref["manifest"]:
            raise RuntimeError(f"restore receipt mismatch: {receipt}")
        for field in ("stop_us", "serve_us", "fs_us", "load_us", "resume_us",
                      "total_us"):
            if not isinstance(tm.get(field), (int, float)) or tm[field] <= 0:
                raise RuntimeError(f"restore timing {field} missing: {tm}")
        # A restore spawns a fresh FC with stdout guest.log truncated.
        self.glog_off = 0
        ckpt_seq = self._ckpt_seq[label]
        resume = extra.get("resume_step")
        self._write_go(ckpt_seq, resume if resume is not None else "-",
                       lineage=f"restore{restore_n}")
        latency_us = int((time.perf_counter() - t0) * 1e6)
        m = {
            "verb": "rollback", "label": label, "status": "ok",
            "latency_us": latency_us, "rss_bytes_delta": 0,
            "store_bytes_delta": 0, "mode": "restore",
            "target_commit": ref["commit"], "target_manifest": ref["manifest"],
            "manifest_depth": ref["manifest_depth"],
            "runtime_live_deferred": True, "timings": tm,
            "resume_token": receipt.get("resume_token"),
        }
        return m

    def wait_done(self):
        # Parent wait_done tails self.sandbox/guest.log, detects ASRUN_DONE,
        # extracts steps-log.csv and reports a dead FC via self.fc_proc. The
        # Runtime server plays the liveness-probe role.
        self.fc_proc = self._server
        return super().wait_done()

    def teardown(self):
        if self._created and self._server is not None and \
                self._server.poll() is None:
            try:
                self._request(self._next_op("gate14-stop"), {"kind": "stop"},
                              timeout=60.0)
            except Exception:  # noqa: BLE001 — best-effort cleanup
                pass
        if self._server is not None and self._server.poll() is None:
            try:
                self._server.send_signal(signal.SIGTERM)
                self._server.wait(timeout=10)
            except Exception:  # noqa: BLE001
                try:
                    self._server.kill()
                    self._server.wait(timeout=5)
                except Exception:  # noqa: BLE001
                    pass
        if self._server_log is not None:
            try:
                self._server_log.close()
            except OSError:
                pass
        run_dir = self.run_dir / "run"
        run_dir.mkdir(parents=True, exist_ok=True)
        for name in ("guest.log", "nydusd.log", "nydusd-cfg.json",
                     "fc.log", "serve.log"):
            src = self.sandbox / name
            if src.exists():
                try:
                    shutil.copy2(src, run_dir / name)
                except OSError:
                    pass
        collect_coverage_probes(self.run_dir)
        self._write_teardown_evidence()
        # Remove the cell's sandbox/state/store unless explicitly kept; logs
        # and the Runtime request transcript were copied to run_dir above.
        if not os.environ.get("AGENTVFS_RUNTIME_KEEP") and \
                not cumulative_enabled():
            shutil.rmtree(self.cell, ignore_errors=True)

    def _write_teardown_evidence(self):
        needle = str(self.cell)
        leaked = []
        try:
            for entry in os.scandir("/proc"):
                if not entry.name.isdigit():
                    continue
                pid = int(entry.name)
                if pid == os.getpid():
                    continue
                try:
                    raw = pathlib.Path(f"/proc/{pid}/cmdline").read_bytes()
                except OSError:
                    continue
                parts = [p.decode("utf-8", "replace")
                         for p in raw.split(b"\0") if p]
                if not parts:
                    continue
                base = os.path.basename(parts[0])
                if base not in ("firecracker", "nydusd", "memsnap",
                                "agentvfs-sandbox"):
                    continue
                if any(needle in arg for arg in parts):
                    leaked.append({"pid": pid, "role": base,
                                   "cmdline": parts[:4]})
        except OSError:
            pass
        try:
            (self.run_dir / "run" / "runtime-teardown.json").write_text(
                json.dumps({"cell": needle, "leaked_processes": leaked,
                            "requests": len(self._runtime_requests)},
                           indent=1) + "\n")
        except OSError:
            pass

    # --------------------------------------------- cumulative store (metric)
    def cumulative_store_paths(self):
        return [self._store_path()] if cumulative_enabled() else []

    def cumulative_store_split(self):
        if not cumulative_enabled():
            return None, None, None
        s = self._store_path()
        return (du_bytes(s / "data.pack"), du_bytes(s / "mem.pack"),
                "fs=data.pack; mem=mem.pack; meta.log+index snaps ride total only")
