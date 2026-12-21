#!/usr/bin/env python3
"""Thin agent-state caller for the Rust Sandbox Runtime (Phase 5).

Python owns annotation, fixture paths, replay validation and metrics formatting.
The Runtime owns the FC lifecycle, ATVERB dispatch, GO responses, checkpoints,
restore/rollback and fork child execution. There is no Python watcher, FIFO
writer, memory transaction or adapter-only checkpoint state machine.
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

from adapters_fc import FC, NYDUSD, MEMSNAP, FIX
from adapters_git import (collect_coverage_probes, cumulative_enabled,
                          cumulative_store_root, du_bytes,
                          wait_done_timeout_s)

PROTOCOL_VERSION = 1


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


def _legacy_compat_config():
    """Read legacy environment once at the harness/Runtime compatibility edge."""
    def first(*names, default=None):
        for name in names:
            value = os.environ.get(name)
            if value is not None:
                return value
        return default

    restore = first("AGENTVFS_FC_RESTORE", default="uffd")
    block = first("AGENTVFS_FC_BLOCK", default="0").lower()
    if restore == "file" or block in ("1", "true", "on"):
        raise RuntimeError("legacy file/block mode requires AGENTVFS_RUNTIME=legacy")
    capture = ("fs_only" if first("AGENTVFS_RUNTIME_CAPTURE") == "fs_only" or
               first("AGENTVFS_FC_CKPT") == "fs" else "live_deferred")
    prefault = first("AGENTVFS_FC_PREFAULT", default="1").lower() \
        not in ("0", "false", "off")
    return {
        "base": first("AGENTVFS_RUNTIME_SANDBOX_BASE",
                      "AGENTVFS_FC_SANDBOX_BASE", default="/mnt/disk/p5t/rt"),
        "fixture": first("AGENTVFS_RUNTIME_FC_FIXTURE"),
        "kernel": first("AGENTVFS_RUNTIME_FC_KERNEL", "AGENTVFS_FC_KERNEL"),
        "initrd": first("AGENTVFS_RUNTIME_FC_INITRD", "AGENTVFS_FC_INITRD"),
        "sandbox_bin": first("AGENTVFS_RUNTIME_SANDBOX_BIN",
                             "AGENTVFS_SANDBOX_BIN"),
        "nydusd_bin": first("AGENTVFS_RUNTIME_NYDUSD_BIN",
                            "AGENTVFS_NYDUSD_BIN", default=str(NYDUSD)),
        "fc_bin": first("AGENTVFS_RUNTIME_FC_BIN", "AGENTVFS_FC_BIN",
                        default=str(FC)),
        "memsnap_bin": first("AGENTVFS_RUNTIME_MEMSNAP_BIN",
                             "AGENTVFS_MEMSNAP_BIN", default=str(MEMSNAP)),
        "mem_mib": int(first("AGENTVFS_RUNTIME_FC_MEM_MIB",
                             "AGENTVFS_FC_MEM_MIB", default="4096")),
        "capture": capture,
        "prefault": prefault,
        "fork_serve": first("AGENTVFS_RUNTIME_FORK_SERVE", default="family"),
        "fc_warm": int(first("AGENTVFS_RUNTIME_FC_POOL", default="0")),
        "keep": bool(first("AGENTVFS_RUNTIME_KEEP")),
    }


class RuntimeFcAdapter:
    name = "agentvfs-fc"
    runtime_drives_guest = True

    def __init__(self, cfg):
        self.cfg = cfg
        self.iid = cfg["instance"]
        self.shape = cfg["shape"]
        self.run_dir = Path(cfg["run_dir"])
        self.compat = _legacy_compat_config()
        self.cell = Path(self.compat["base"]) / str(os.getpid())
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
        self._runtime_requests = []
        self._guest_receipt = None
        self._metrics = []
        self._metric_checkpoints = {}
        self._metric_checkpoint_labels = set()
        self.prepare_s = None
        self.fc_proc = None

    def _fixture_root(self):
        base = self.compat["fixture"]
        if base:
            path = Path(base)
            if (path / self.iid).is_dir():
                return path / self.iid
            if (path / "boot.rafs").is_file():
                return path
        return FIX / self.iid

    def _kernel_path(self):
        if self.compat["kernel"]:
            return Path(self.compat["kernel"])
        return self._fixture_root().parent / "vmlinuz"

    def _initrd_path(self):
        if self.compat["initrd"]:
            return Path(self.compat["initrd"])
        return self._fixture_root().parent / "irfs.cpio.gz"

    def _store_path(self):
        if cumulative_enabled():
            path = cumulative_store_root() / self.name / "store"
            path.mkdir(parents=True, exist_ok=True)
            return path
        return self._store

    def _next_op(self, prefix):
        self._op_seq += 1
        return f"{prefix}-{self._op_seq}"

    def _record(self, request, response):
        self._runtime_requests.append({"request": request, "response": response})
        try:
            (self.run_dir / "run" / "runtime-requests.jsonl").write_text(
                "\n".join(json.dumps(row, sort_keys=True)
                          for row in self._runtime_requests) + "\n")
        except OSError:
            pass

    def _request(self, op_id, body, timeout=600.0):
        return self._request_handle(op_id, self._sandbox_id, self._generation,
                                    body, timeout)

    def _request_handle(self, op_id, sandbox_id, generation, body,
                        timeout=600.0):
        request, response = _runtime_request(
            self._rt_sock, op_id, sandbox_id, generation, body, timeout)
        self._record(request, response)
        return request, response

    @staticmethod
    def _require_ok(response, what):
        if response.get("status") != "ok":
            raise RuntimeError(f"{what} failed: {json.dumps(response)[:2000]}")
        return response.get("receipt", {})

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
        if not self.compat["sandbox_bin"]:
            raise RuntimeError("AGENTVFS_RUNTIME_SANDBOX_BIN is not set")
        boot_args = ("console=ttyS0 reboot=k panic=1 pci=off "
                     f"asshape={self.shape}")
        if not self.compat["prefault"]:
            boot_args += " asprefault=0"
        if self.compat["capture"] == "fs_only":
            boot_args += " asfsdrain=1"
        mem = ({"capture": "fs_only"} if self.compat["capture"] == "fs_only" else {
            "capture": "live_deferred", "land": "deferred", "dirty": "union",
            "prefault": "required" if self.compat["prefault"] else "opt_out",
            "root_guard": "swap_clean", "sparse": True, "flatten_every": 16,
        })
        branch = (f"cum-{os.getpid()}-{time.time_ns()}"
                  if cumulative_enabled() else "main")
        return {
            "sandbox_dir": str(self.sandbox),
            "store": str(self._store_path()),
            "branch": branch,
            "bootstrap": str(boot),
            "nydusd": {
                "binary": str(self.compat["nydusd_bin"]),
                "request_queues": 1,
                "entry_timeout_ms": 1000,
                "attr_timeout_ms": 1000,
                "blobs_dir": str(blobs),
                "cache_dir": str(self._cache),
            },
            "vmm": "firecracker",
            "firecracker": {
                "binary": str(self.compat["fc_bin"]),
                "kernel_image": str(kernel),
                "initrd": str(initrd),
                "vcpu_count": 2,
                "mem_size_mib": self.compat["mem_mib"],
                "boot_args": boot_args,
            },
            "mem": mem,
            "socket_dir": str(self._sdir),
            "fork_serve": self.compat["fork_serve"],
            "agentvfs": {},
            "pool": {"fc_warm": self.compat["fc_warm"]},
            "timeouts": {"ready_ms": 60000, "quiesce_ms": 60000,
                         "land_ms": 180000, "operation_ms": 300000},
            "kill_escalation": {"term_grace_ms": 3000, "kill_grace_ms": 3000},
        }

    def _start_server(self):
        self._server_log = open(self.run_dir / "run" / "runtime-server.log", "wb")
        env = dict(os.environ)
        env["AGENTVFS_MEMSNAP_BIN"] = str(self.compat["memsnap_bin"])
        self._server = subprocess.Popen([
            self.compat["sandbox_bin"], "serve",
            "--socket", str(self._rt_sock),
            "--state-dir", str(self._state_dir),
            "--workers", "4", "--backend", "fc",
        ], stdin=subprocess.DEVNULL, stdout=self._server_log,
            stderr=subprocess.STDOUT, env=env, start_new_session=True)
        self.fc_proc = self._server

        def ready():
            if self._server.poll() is not None:
                return "exited"
            try:
                mode = self._rt_sock.stat().st_mode
            except OSError:
                return None
            return True if mode & 0o170000 == 0o140000 else None

        if _wait_for(ready, 10.0, 0.02) is not True:
            detail = ""
            try:
                detail = (self.run_dir / "run" / "runtime-server.log").read_text(
                    errors="replace")[-2000:]
            except OSError:
                pass
            raise RuntimeError(f"runtime server failed to bind: {detail}")

    def prepare(self):
        started = time.perf_counter()
        (self.run_dir / "run").mkdir(parents=True, exist_ok=True)
        if self.compat["capture"] == "live_deferred" and \
                not os.access("/dev/userfaultfd", os.R_OK | os.W_OK):
            raise RuntimeError("/dev/userfaultfd not accessible")
        if self.cell.exists():
            shutil.rmtree(self.cell, ignore_errors=True)
        for directory in (self.sandbox, self._sdir, self._state_dir, self._cache):
            directory.mkdir(parents=True, exist_ok=True)
        self._store_path()
        config = self._config()
        (self.run_dir / "run" / "runtime-config.json").write_text(
            json.dumps(config, indent=1) + "\n")
        phase_started = time.perf_counter()
        self._start_server()
        runtime_server_us = max(1, int((time.perf_counter() - phase_started) * 1e6))
        phase_started = time.perf_counter()
        _, response = self._request(self._next_op("runtime-create"),
                                    {"kind": "create", "config": config})
        create_receipt = self._require_ok(response, "runtime create")
        create_caller_us = max(1, int((time.perf_counter() - phase_started) * 1e6))
        if create_receipt.get("state") != "preparing":
            raise RuntimeError("runtime create did not enter preparing")
        self._created = True
        phase_started = time.perf_counter()
        _, response = self._request(self._next_op("runtime-start"), {"kind": "start"})
        start_receipt = self._require_ok(response, "runtime start")
        start_caller_us = max(1, int((time.perf_counter() - phase_started) * 1e6))
        if start_receipt.get("state") != "running":
            raise RuntimeError("runtime start did not enter running")
        self.prepare_s = time.perf_counter() - started
        (self.run_dir / "run" / "runtime-prepare.json").write_text(json.dumps({
            "prepare_s": self.prepare_s, "capture": self.compat["capture"],
            "owner": "rust_runtime", "python_lifecycle": False,
            "timings": {
                "runtime_server_us": runtime_server_us,
                "create_caller_us": create_caller_us,
                "start_caller_us": start_caller_us,
                "create": create_receipt.get("timings", {}),
                "start": start_receipt.get("timings", {}),
                "total_us": max(1, int(self.prepare_s * 1e6)),
            },
        }, indent=1) + "\n")

    def start_driver(self):
        pass

    def _fork_lengths(self):
        lengths = {}
        for path in self.run_dir.glob("fork-*-suffix.jsonl"):
            match = re.fullmatch(r"fork-(.+)-suffix\.jsonl", path.name)
            if match:
                lengths[match.group(1)] = len(path.read_text().splitlines())
        return lengths

    def _checkpoint_metric(self, event, receipt, metric):
        commit = receipt.get("commit")
        manifest = receipt.get("manifest")
        tree = receipt.get("tree_root")
        depth = receipt.get("manifest_depth")
        if not (isinstance(commit, str) and len(commit) == 64 and
                isinstance(tree, str) and len(tree) == 64):
            raise RuntimeError(f"checkpoint identity missing: {receipt}")
        live = self.compat["capture"] == "live_deferred"
        if live and not (isinstance(manifest, str) and len(manifest) == 64 and
                         isinstance(depth, int) and depth >= 0 and
                         receipt.get("runtime_snapshot_ref") == manifest and
                         receipt.get("runtime_compat")):
            raise RuntimeError(f"live checkpoint pairing missing: {receipt}")
        if not live and manifest is not None:
            raise RuntimeError(f"fs-only checkpoint carried memory: {receipt}")
        label = event["request"].get("label")
        root = not self._metric_checkpoint_labels
        self._metric_checkpoint_labels.add(label)
        self._metric_checkpoints[label] = {"manifest": manifest, "depth": depth}
        metric.update({
            "manifest": manifest, "commit": commit, "tree_root": tree,
            "manifest_depth": depth, "root": root,
            "lineage_advanced": bool(receipt.get("lineage_advanced")),
            "runtime_live_deferred": live,
            "timings": receipt.get("timings", {}),
            "watermark": receipt.get("watermark"),
        })

    def _rollback_metric(self, event, receipt, metric):
        live = self.compat["capture"] == "live_deferred"
        expected = "restore" if live else "rollback"
        if receipt.get("kind") != expected:
            raise RuntimeError(f"rollback receipt mismatch: {receipt}")
        label = event["request"].get("label")
        target = self._metric_checkpoints.get(label, {})
        metric.update({
            "mode": "restore" if live else "inplace",
            "target_commit": receipt.get("target_commit"),
            "target_manifest": receipt.get("target_manifest"),
            "manifest_depth": target.get("depth"),
            "runtime_live_deferred": live,
            "timings": receipt.get("timings", {}),
            "resume_token": receipt.get("resume_token"),
        })

    @staticmethod
    def _fork_metric(event, receipt, metric):
        children = event.get("children", [])
        metric.update({
            "n": len(children), "children": [{
                "idx": index, "create_us": child.get("create_us", 0),
                "create_wall_us": child.get("create_wall_us", 0),
                "load_us": child.get("load_us", 0),
                "done_us": child.get("done_us"), "done": bool(child.get("done")),
                "stopped": bool(child.get("stopped")),
                "stop_error": child.get("stop_error"),
                "store_bytes": child.get("store_bytes", 0),
                "timings": child.get("timings", {}),
            } for index, child in enumerate(children, 1)],
            "store_bytes_delta": sum(child.get("store_bytes", 0)
                                     for child in children),
            "runtime_live_deferred": True,
            "family_serve": receipt.get("family_serve"),
            "timings_us": receipt.get("timings_us"),
            "timings": receipt.get("timings", {}),
            "parent_checkpoint": receipt.get("parent_checkpoint"),
        })
        if any(not child.get("done") or not child.get("stopped") or
               child.get("stop_error") for child in children):
            metric["status"] = "failed"

    def _event_metric(self, event):
        request = event["request"]
        receipt = event.get("receipt") or {}
        metric = {
            "verb": event["verb"], "label": request.get("label"),
            "seq": event["seq"], "pc": request.get("pc"),
            "latency_us": event.get("latency_us", 0),
            "store_bytes_delta": event.get("store_bytes_delta", 0),
            "store_bytes_total": event.get("store_bytes_total"),
            "fs_store_bytes": event.get("fs_store_bytes"),
            "mem_store_bytes": event.get("mem_store_bytes"),
            "rss_bytes_delta": 0,
            "status": "ok" if not event.get("error") and event.get("responded")
                      else "failed",
            "runtime_owner": "rust", "responded": bool(event.get("responded")),
        }
        if event.get("error"):
            metric["note"] = json.dumps(event["error"], sort_keys=True)
        if event["verb"] == "checkpoint" and receipt:
            self._checkpoint_metric(event, receipt, metric)
        elif event["verb"] == "rollback" and receipt:
            self._rollback_metric(event, receipt, metric)
        elif event["verb"] == "fork" and receipt:
            self._fork_metric(event, receipt, metric)
        return metric

    def _land_guest_logs(self, text):
        match = re.search(r"ASRUN_LOG_BEGIN\n(.*?)ASRUN_LOG_END", text, re.S)
        if match:
            (self.run_dir / "run" / "steps-log.csv").write_text(match.group(1))
        match = re.search(r"ASRUN_EXECLOG_BEGIN\n(.*?)ASRUN_EXECLOG_END", text, re.S)
        if match:
            (self.run_dir / "run" / "exec.log").write_text(match.group(1))
        elif "ASRUN_EXECLOG_BEGIN" in text:
            match = re.search(r"ASRUN_EXECLOG_BEGIN\n(.*)", text, re.S)
            (self.run_dir / "run" / "exec-log-partial.txt").write_text(match.group(1))

    def wait_done(self):
        timeout_s = wait_done_timeout_s(3600)
        options = {
            "done_timeout_ms": int(timeout_s * 1000),
            "fork_timeout_ms": int(wait_done_timeout_s(600) * 1000),
            "max_events": 4096,
            "fork_lengths": self._fork_lengths(),
            "measure_store_bytes": cumulative_enabled(),
        }
        _, response = self._request(
            self._next_op("runtime-guest-run"),
            {"kind": "guest_run", "options": options}, timeout=timeout_s + 120)
        receipt = self._require_ok(response, "runtime guest_run")
        if receipt.get("kind") != "guest_run":
            raise RuntimeError(f"guest_run returned wrong receipt: {receipt}")
        self._guest_receipt = receipt
        self._metrics = [self._event_metric(event)
                         for event in receipt.get("events", [])]
        text = self.sandbox.joinpath("guest.log").read_text(errors="replace") \
            if self.sandbox.joinpath("guest.log").exists() else ""
        self._land_guest_logs(text)
        if not receipt.get("done"):
            raise RuntimeError(f"guest stopped before ASRUN_DONE: "
                               f"{json.dumps(receipt.get('events', [])[-1:])[:2000]}")

    def drain_metrics(self):
        metrics, self._metrics = self._metrics, []
        return metrics

    def _stop_children(self):
        children = self._guest_receipt.get("children", []) \
            if self._guest_receipt else []
        for index, child in enumerate(children, 1):
            if child.get("stopped"):
                continue
            handle = child["handle"]
            try:
                _, response = self._request_handle(
                    f"runtime-child-stop-{index}-{os.getpid()}",
                    handle["sandbox_id"], handle["generation"],
                    {"kind": "stop"}, timeout=30.0)
                if response.get("status") != "ok":
                    _, response = self._request_handle(
                        f"runtime-child-kill-{index}-{os.getpid()}",
                        handle["sandbox_id"], handle["generation"],
                        {"kind": "kill"}, timeout=30.0)
                child["stopped"] = response.get("status") == "ok"
            except Exception:
                pass

    def teardown(self):
        self._stop_children()
        if self._created and self._server is not None and self._server.poll() is None:
            try:
                _, response = self._request(self._next_op("runtime-stop"),
                                            {"kind": "stop"}, timeout=60.0)
                if response.get("status") != "ok":
                    self._request(self._next_op("runtime-kill"), {"kind": "kill"},
                                  timeout=60.0)
            except Exception:
                pass
        if self._server is not None and self._server.poll() is None:
            try:
                self._server.send_signal(signal.SIGTERM)
                self._server.wait(timeout=10)
            except Exception:
                try:
                    self._server.kill()
                    self._server.wait(timeout=5)
                except Exception:
                    pass
        if self._server_log is not None:
            self._server_log.close()
        run_dir = self.run_dir / "run"
        run_dir.mkdir(parents=True, exist_ok=True)
        for name in ("guest.log", "nydusd.log", "nydusd-cfg.json", "fc.log",
                     "serve.log"):
            source = self.sandbox / name
            if source.exists():
                try:
                    shutil.copy2(source, run_dir / name)
                except OSError:
                    pass
        for source in self.sandbox.glob("guest-restore*-pre.log"):
            try:
                shutil.copy2(source, run_dir / source.name)
            except OSError:
                pass
        children = self._guest_receipt.get("children", []) \
            if self._guest_receipt else []
        for child in children:
            for name in ("guest.log", "serve.log", "nydusd.log", "fc.log"):
                source = Path(child["sandbox_dir"]) / name
                suffix = child["handle"]["sandbox_id"].replace(self._sandbox_id, "")
                destination = run_dir / f"{name[:-4]}{suffix}.log"
                if source.exists() and not destination.exists():
                    try:
                        shutil.copy2(source, destination)
                    except OSError:
                        pass
        collect_coverage_probes(self.run_dir)
        self._write_teardown_evidence()
        if not self.compat["keep"] and not cumulative_enabled():
            shutil.rmtree(self.cell, ignore_errors=True)

    def _write_teardown_evidence(self):
        needle = str(self.cell)
        leaked = []
        try:
            for entry in os.scandir("/proc"):
                if not entry.name.isdigit() or int(entry.name) == os.getpid():
                    continue
                try:
                    raw = pathlib.Path(f"/proc/{entry.name}/cmdline").read_bytes()
                except OSError:
                    continue
                parts = [part.decode("utf-8", "replace")
                         for part in raw.split(b"\0") if part]
                if not parts:
                    continue
                base = os.path.basename(parts[0])
                if base in ("firecracker", "nydusd", "memsnap", "memsnap-driver",
                            "agentvfs-sandbox") and any(needle in arg for arg in parts):
                    leaked.append({"pid": int(entry.name), "role": base,
                                   "cmdline": parts[:4]})
        except OSError:
            pass
        (self.run_dir / "run" / "runtime-teardown.json").write_text(json.dumps({
            "cell": needle, "leaked_processes": leaked,
            "requests": len(self._runtime_requests),
            "guest_driver": "rust", "python_watcher": False,
            "log_truncations": (self._guest_receipt or {}).get("log_truncations", 0),
        }, indent=1) + "\n")

    def cumulative_store_paths(self):
        return [self._store_path()] if cumulative_enabled() else []

    def cumulative_store_split(self):
        if not cumulative_enabled():
            return None, None, None
        store = self._store_path()
        return (du_bytes(store / "data.pack"), du_bytes(store / "mem.pack"),
                "fs=data.pack; mem=mem.pack; meta.log+index snaps ride total only")
