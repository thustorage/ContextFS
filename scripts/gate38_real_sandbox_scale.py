#!/usr/bin/env python3
"""P147 real Firecracker/KVM collaboration and resource evidence.

Each agent owns an independent store, nydusd, and Firecracker process. Agents
write through virtiofs and checkpoint real commits. Agent 0 and the integration
authority are SIGKILLed after durable checkpoints/reports. The final DAG is
verified on the host and final content in a fresh guest. No external LLM,
memsnap, runtime transfer, hard RSS
bound, or 100-sandbox claim is implied. The optional p149 real_workload path
replaces guest writes with frozen real-LLM effects and digest checks while
keeping this default p147 behavior unchanged.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import http.client
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import traceback
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO_ROOT / "sdk" / "python"))

from agentvfs import RepoClient  # noqa: E402
from dogfood import Sidecar, write_host_file  # noqa: E402


class GateError(RuntimeError):
    pass


def require(condition: bool, message: str) -> None:
    if not condition:
        raise GateError(message)


def milliseconds(start: float) -> float:
    return (time.perf_counter() - start) * 1000.0


def short_socket_path(directory: Path, tag: str, kind: str) -> Path:
    digest = hashlib.sha256(str(directory.resolve()).encode("utf-8")).hexdigest()[:16]
    root = Path(os.environ.get("AGENTVFS_GATE_SOCKET_ROOT", "/tmp"))
    root.mkdir(parents=True, exist_ok=True)
    path = Path(f"{root}/p147-{digest}-{tag}-{kind}.sock")
    encoded = os.fsencode(path)
    require(
        len(encoded) < 108,
        f"UNIX socket path too long ({len(encoded)} bytes; max 107): {path}; "
        "set AGENTVFS_GATE_SOCKET_ROOT to a shorter directory",
    )
    return path


class GateSidecar(Sidecar):
    def __init__(self, directory: str, tag: str) -> None:
        super().__init__(directory, tag)
        self.socket = str(short_socket_path(Path(directory), tag, "repo"))

    def shutdown(self) -> None:
        super().shutdown()
        try:
            os.unlink(self.socket)
        except FileNotFoundError:
            pass

    def kill9(self) -> None:
        super().kill9()
        try:
            os.unlink(self.socket)
        except FileNotFoundError:
            pass


def write_json(path: Path, value: object) -> None:
    path.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def proc_metrics(pid: int) -> tuple[int, int] | None:
    try:
        fields = {}
        with open(f"/proc/{pid}/status", encoding="utf-8") as handle:
            for line in handle:
                if line.startswith(("VmRSS:", "VmHWM:")):
                    name, value, unit = line.split()
                    require(unit == "kB", f"unexpected /proc status line: {line!r}")
                    fields[name] = int(value) * 1024
        return fields["VmRSS:"], fields["VmHWM:"]
    except (FileNotFoundError, ProcessLookupError, KeyError):
        return None


class ProcessOwner:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._processes: list[subprocess.Popen] = []

    def track(self, process: subprocess.Popen) -> subprocess.Popen:
        with self._lock:
            self._processes.append(process)
        return process

    def assert_exited(self) -> None:
        with self._lock:
            running = [process.pid for process in self._processes if process.poll() is None]
        require(not running, f"processes still running after gate cleanup: {running}")

    def cleanup(self) -> None:
        with self._lock:
            processes = list(self._processes)
        for process in processes:
            if process.poll() is None:
                process.kill()
        for process in processes:
            try:
                process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                pass


class ResourceSampler:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._entries: list[tuple[str, subprocess.Popen]] = []
        self._stop = threading.Event()
        self._samples = 0
        self._peak = 0
        self._role_peak: dict[str, int] = {}
        self._hwm: dict[int, int] = {}
        self._thread: threading.Thread | None = None

    def register(self, role: str, process: subprocess.Popen) -> None:
        with self._lock:
            self._entries.append((role, process))

    def start(self) -> None:
        self._thread = threading.Thread(target=self._run, name="p147-rss", daemon=True)
        self._thread.start()

    def _sample(self) -> None:
        with self._lock:
            entries = list(self._entries)
        total = 0
        roles: dict[str, int] = {}
        for role, process in entries:
            if process.poll() is not None:
                continue
            metrics = proc_metrics(process.pid)
            if metrics is None:
                continue
            rss, hwm = metrics
            total += rss
            roles[role] = roles.get(role, 0) + rss
            self._hwm[process.pid] = max(self._hwm.get(process.pid, 0), hwm)
        self._samples += 1
        self._peak = max(self._peak, total)
        for role, rss in roles.items():
            self._role_peak[role] = max(self._role_peak.get(role, 0), rss)

    def _run(self) -> None:
        while not self._stop.wait(0.05):
            self._sample()

    def finish(self) -> dict:
        self._stop.set()
        if self._thread is not None:
            self._thread.join(timeout=5)
            require(not self._thread.is_alive(), "resource sampler did not stop")
        self._sample()
        return {
            "sample_interval_ms": 50,
            "samples": self._samples,
            "sampled_peak_rss_bytes": self._peak,
            "sampled_peak_rss_by_role": dict(sorted(self._role_peak.items())),
            "sum_observed_process_hwm_bytes": sum(self._hwm.values()),
            "scope": "post-preparation sandbox, recovery, integration, and final-verifier phases",
            "note": "50 ms process sampling, not a kernel-global or hard memory bound",
            "hwm_note": "sum of per-process observed maxima at different times, not an instantaneous aggregate",
            "firecracker_note": "Firecracker RSS includes each 512 MiB guest RAM mapping, not only agentvfs overhead",
        }


class UnixHttpConnection(http.client.HTTPConnection):
    def __init__(self, path: Path, timeout: float = 60.0) -> None:
        super().__init__("localhost", timeout=timeout)
        self.path = path

    def connect(self) -> None:
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(self.timeout)
        self.sock.connect(str(self.path))


def unix_http(path: Path, method: str, route: str, body: dict | None = None) -> dict:
    connection = UnixHttpConnection(path)
    try:
        payload = None if body is None else json.dumps(body, separators=(",", ":"))
        headers = {"Content-Type": "application/json"} if payload is not None else {}
        connection.request(method, route, body=payload, headers=headers)
        response = connection.getresponse()
        raw = response.read()
        text = raw.decode("utf-8", "replace")
        require(
            200 <= response.status < 300,
            f"{method} {route} returned HTTP {response.status}: {text}",
        )
        return json.loads(text) if text.strip() else {}
    except (OSError, http.client.HTTPException, json.JSONDecodeError) as error:
        raise GateError(f"{method} {route} over {path} failed: {error}") from error
    finally:
        connection.close()


def wait_for_paths(paths: list[Path], process: subprocess.Popen, timeout: float = 30.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if all(path.exists() for path in paths):
            return
        if process.poll() is not None:
            raise GateError(f"process {process.pid} exited with {process.returncode} before sockets appeared")
        time.sleep(0.05)
    raise GateError(f"timed out waiting for sockets: {[str(path) for path in paths]}")


def wait_for_marker(path: Path, marker: str, process: subprocess.Popen, timeout: float = 120.0) -> str:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            text = path.read_text(encoding="utf-8", errors="replace")
        except FileNotFoundError:
            text = ""
        if marker in text:
            return text
        if process.poll() is not None:
            raise GateError(
                f"process {process.pid} exited with {process.returncode} before {marker}: {text[-3000:]}"
            )
        time.sleep(0.05)
    tail = path.read_text(encoding="utf-8", errors="replace")[-3000:] if path.exists() else ""
    raise GateError(f"timed out waiting for {marker} in {path}: {tail}")


def pack_initramfs(source: Path, output: Path) -> None:
    with output.open("wb") as handle:
        subprocess.run(
            "find . | cpio -o -H newc --quiet | gzip",
            cwd=source,
            shell=True,
            stdout=handle,
            check=True,
        )


def prepare_child(
    integration_store: Path,
    base: str,
    directory: Path,
    owner: ProcessOwner,
    sampler: ResourceSampler | None = None,
) -> None:
    directory.mkdir(parents=True, exist_ok=True)
    sidecar = GateSidecar(str(directory), "prep")
    try:
        sidecar.start()
        owner.track(sidecar.process)
        if sampler is not None:
            sampler.register("authority", sidecar.process)
        client = RepoClient(sidecar.socket, timeout=120.0)
        fetched = client.call(
            "fetch",
            source_store=str(integration_store),
            source_ref="main",
            remote_ref="remotes/integration/main",
            source_parents=[],
        )
        require(fetched["commit"] == base, f"child fetched {fetched['commit']}, wanted {base}")
        client.workspace_create("main", "main", from_head=base)
        require(client.status("main")["head"] == base, "child branch does not start at base")
        client.checkpoint()
        sidecar.shutdown()
    finally:
        sidecar.shutdown()


def resolve_fan_in(client: RepoClient, operation_id: str, report: dict, count: int) -> dict:
    for _ in range(3 * count + 8):
        report = client.fan_in_continue("main-api", operation_id)
        if report["status"] == "Complete":
            return report
        for step in report["steps"]:
            if "Conflicted" not in step["status"]:
                continue
            plan_id = step["status"]["Conflicted"]["plan"]["id"]
            plan = client.merge_status(plan_id)
            for conflict in plan["conflicts"]:
                if conflict.get("resolution") is None:
                    client.merge_resolve(plan_id, path=conflict["path"], resolution="theirs")
    raise GateError(f"fan-in did not converge: {json.dumps(report)}")


class Sandbox:
    def __init__(
        self,
        tag: str,
        directory: Path,
        fixture: Path,
        nydusd: Path,
        firecracker: Path,
        owner: ProcessOwner,
        sampler: ResourceSampler | None,
        run_id: str,
        index: int | None = None,
        expected: dict[str, str] | None = None,
        expected_digests: dict[str, str] | None = None,
        effect: dict | None = None,
    ) -> None:
        self.tag = tag
        self.directory = directory
        self.fixture = fixture
        self.nydusd = nydusd
        self.firecracker = firecracker
        self.owner = owner
        self.sampler = sampler
        self.run_id = run_id
        self.index = index
        self.expected = expected
        self.expected_digests = expected_digests
        self.effect = effect
        self.api_socket = short_socket_path(directory, tag, "api")
        self.vhost_socket = short_socket_path(directory, tag, "vhost")
        self.fc_socket = short_socket_path(directory, tag, "fc")
        self.guest_log = directory / "guest.log"
        self.fc_log = directory / "fc.log"
        self.instance = directory / "instance"
        self.initramfs = directory / "initramfs.cpio.gz"
        self.nydusd_process: subprocess.Popen | None = None
        self.fc_process: subprocess.Popen | None = None
        self.fifo_fd: int | None = None
        self._handles = []
        self._boot_started = 0.0
        self.boot_ms = 0.0
        self.writes_ms = 0.0

    @property
    def marker(self) -> str:
        phase = "P149" if self.effect is not None or self.expected_digests is not None else "P147"
        return f"{phase}_{self.tag.upper().replace('-', '_')}"

    def _init_script(self) -> str:
        prefix = """#!/bin/sh
mount -t proc none /proc
mount -t sysfs none /sys
mount -t devtmpfs none /dev
insmod /lib/modules/virtiofs.ko
mkdir -p /mnt/vfs
mount -t virtiofs agentvfs /mnt/vfs || { echo MOUNT_FAILED; reboot -f; exec /bin/sh; }
V=/mnt/vfs
"""
        if self.expected is not None or self.expected_digests is not None:
            checks = [f"echo {self.marker}_MOUNT_OK"]
            for path, value in sorted((self.expected or {}).items()):
                checks.append(
                    f"if [ \"$(cat $V{path} 2>/dev/null)\" = '{value}' ]; then "
                    f"echo {self.marker}_OK {path}; else "
                    f"echo {self.marker}_FAIL {path} got=\"$(cat $V{path} 2>/dev/null)\"; fi"
                )
            for path, digest in sorted((self.expected_digests or {}).items()):
                checks.append(
                    f"if [ \"$(sha256sum $V{path} 2>/dev/null | cut -d' ' -f1)\" = '{digest}' ]; then "
                    f"echo {self.marker}_OK {path}; else "
                    f"echo {self.marker}_FAIL {path} sha256-mismatch; fi"
                )
            checks.extend(
                [
                    f"echo {self.marker}_DONE",
                    "reboot -f",
                    "exec /bin/sh",
                ]
            )
            return prefix + "\n".join(checks) + "\n"
        require(self.index is not None, "ordinary sandbox requires an agent index")
        unique = f"agent-{self.index}-{self.run_id}"
        shared = f"shared-agent-{self.index}-{self.run_id}"
        script = prefix + f"echo {self.marker}_MOUNT_OK\n"
        script += "if [ \"$(cat $V/base.txt)\" = 'base-v1' ]; then echo BASE_OK; else echo BASE_FAIL; fi\n"
        script += f"mkdir -p $V/agents\nprintf '%s\\n' '{unique}' > $V/agents/agent-{self.index}.txt\n"
        effect_verify = ""
        if self.effect is not None:
            raw_path = self.effect["path"]
            require(raw_path.startswith("/testbed/"), f"real effect is outside /testbed: {raw_path}")
            vpath = raw_path.removeprefix("/testbed")
            parent = str(Path(vpath).parent)
            digest = self.effect["sha256"]
            script += f"mkdir -p $V{parent}\n"
            script += f"base64 -d > $V{vpath} <<'P149_EFFECT'\n{self.effect['content_b64']}\nP149_EFFECT\n"
            effect_verify = (
                f"if [ \"$(sha256sum $V{vpath} | cut -d' ' -f1)\" = '{digest}' ]; then "
                f"echo {self.marker}_EFFECT_OK; else echo {self.marker}_EFFECT_FAIL; fi\n"
            )
            script += effect_verify
        elif self.index < 2:
            script += f"printf '%s\\n' '{shared}' > $V/shared.txt\n"
        script += f"""sync
if [ "$(cat $V/agents/agent-{self.index}.txt)" = '{unique}' ]; then echo {self.marker}_WRITE_OK; else echo {self.marker}_WRITE_FAIL; fi
echo {self.marker}_WRITES_DONE
read -t 180 GO < /dev/ttyS0
if [ "$(cat $V/agents/agent-{self.index}.txt)" = '{unique}' ]; then echo {self.marker}_REREAD_OK; else echo {self.marker}_REREAD_FAIL; fi
{effect_verify}echo {self.marker}_DONE
reboot -f
exec /bin/sh
"""
        return script

    def prepare(self) -> None:
        self.directory.mkdir(parents=True, exist_ok=True)
        self.instance.mkdir(parents=True, exist_ok=True)
        (self.directory / "cache").mkdir(exist_ok=True)
        shutil.copyfile(self.fixture / "boot.rafs", self.directory / "boot.rafs")
        config = {
            "version": 2,
            "backend": {"type": "localfs", "localfs": {"dir": str(self.fixture / "blobs")}},
            "cache": {
                "type": "blobcache",
                "compressed": False,
                "validate": False,
                "filecache": {"work_dir": str(self.directory / "cache")},
            },
            "rafs": {"mode": "direct", "validate": False, "enable_xattr": True},
            "agentvfs": {
                "store": str(self.directory / "store"),
                "branch": "main",
                "entry_timeout_secs": 1.0,
                "attr_timeout_secs": 1.0,
            },
        }
        write_json(self.directory / "cfg.json", config)
        irfs = self.directory / "irfs"
        shutil.copytree(self.fixture / "irfs2", irfs, symlinks=True)
        (irfs / "tmp").mkdir(exist_ok=True)
        (irfs / "init").write_text(self._init_script(), encoding="utf-8")
        (irfs / "init").chmod(0o755)
        pack_initramfs(irfs, self.initramfs)

    def _spawn(self, command: list[str], stdout, stderr, cwd: Path | None = None, stdin=None):
        process = subprocess.Popen(command, cwd=cwd, stdin=stdin, stdout=stdout, stderr=stderr)
        return self.owner.track(process)

    def start(self) -> None:
        self._boot_started = time.perf_counter()
        nydusd_err = (self.directory / "nydusd.err").open("wb")
        self._handles.append(nydusd_err)
        self.nydusd_process = self._spawn(
            [
                str(self.nydusd),
                "virtiofs",
                "--sock",
                str(self.vhost_socket),
                "--rlimit-nofile",
                "0",
                "--apisock",
                str(self.api_socket),
                "--log-file",
                str(self.directory / "nydusd.log"),
                "--config",
                str(self.directory / "cfg.json"),
                "--bootstrap",
                str(self.directory / "boot.rafs"),
            ],
            subprocess.DEVNULL,
            nydusd_err,
        )
        if self.sampler is not None:
            self.sampler.register("nydusd", self.nydusd_process)
        wait_for_paths([self.vhost_socket, self.api_socket], self.nydusd_process)

        fifo = self.instance / "serial.fifo"
        os.mkfifo(fifo)
        self.fifo_fd = os.open(fifo, os.O_RDWR)
        guest = self.guest_log.open("wb")
        fc_log = self.fc_log.open("wb")
        self._handles.extend([guest, fc_log])
        self.fc_process = self._spawn(
            [str(self.firecracker), "--api-sock", str(self.fc_socket), "--id", f"p147-{self.run_id}-{self.tag}"],
            guest,
            fc_log,
            cwd=self.instance,
            stdin=self.fifo_fd,
        )
        if self.sampler is not None:
            self.sampler.register("firecracker", self.fc_process)
        wait_for_paths([self.fc_socket], self.fc_process)
        unix_http(self.fc_socket, "PUT", "/machine-config", {"vcpu_count": 1, "mem_size_mib": 512})
        unix_http(
            self.fc_socket,
            "PUT",
            "/boot-source",
            {
                "kernel_image_path": str(self.fixture / "vmlinuz"),
                "initrd_path": str(self.initramfs),
                "boot_args": "console=ttyS0 reboot=k panic=1 pci=off",
            },
        )
        unix_http(
            self.fc_socket,
            "PUT",
            "/fs/agentvfs",
            {"fs_id": "agentvfs", "socket": str(self.vhost_socket), "tag": "agentvfs"},
        )
        unix_http(self.fc_socket, "PUT", "/actions", {"action_type": "InstanceStart"})

    def wait_writes(self) -> None:
        wait_for_marker(self.guest_log, f"{self.marker}_MOUNT_OK", self.fc_process)
        self.boot_ms = milliseconds(self._boot_started)
        text = wait_for_marker(self.guest_log, f"{self.marker}_WRITES_DONE", self.fc_process)
        self.writes_ms = milliseconds(self._boot_started)
        require("BASE_OK" in text and "BASE_FAIL" not in text, f"{self.tag} could not read base: {text[-2000:]}")
        require(f"{self.marker}_WRITE_OK" in text, f"{self.tag} guest writes failed: {text[-2000:]}")
        require(f"{self.marker}_WRITE_FAIL" not in text, f"{self.tag} guest write marker failed")
        if self.effect is not None:
            require(f"{self.marker}_EFFECT_OK" in text, f"{self.tag} real effect digest failed: {text[-2000:]}")
            require(f"{self.marker}_EFFECT_FAIL" not in text, f"{self.tag} real effect marker failed")

    def checkpoint(self, base: str) -> tuple[str, float]:
        started = time.perf_counter()
        response = unix_http(self.api_socket, "POST", "/api/v2/agentvfs/checkpoint")
        commit = response.get("commit", "")
        require(len(commit) == 64 and commit != base, f"{self.tag} bad checkpoint: {response}")
        status = unix_http(self.api_socket, "GET", "/api/v2/agentvfs/status")
        require(status.get("commit") == commit, f"{self.tag} status does not name checkpoint: {status}")
        return commit, milliseconds(started)

    def finish_clean(self) -> None:
        require(self.fifo_fd is not None, f"{self.tag} serial fifo is closed")
        os.write(self.fifo_fd, b"GO\n")
        text = wait_for_marker(self.guest_log, f"{self.marker}_DONE", self.fc_process, timeout=60.0)
        require(f"{self.marker}_REREAD_OK" in text, f"{self.tag} post-checkpoint reread failed")
        if self.effect is not None:
            require(text.count(f"{self.marker}_EFFECT_OK") == 2, f"{self.tag} real effect reread failed: {text[-2000:]}")
            require(f"{self.marker}_EFFECT_FAIL" not in text, f"{self.tag} real effect reread marker failed")
        self.fc_process.wait(timeout=30)
        self.nydusd_process.terminate()
        require(self.nydusd_process.wait(timeout=30) == 0, f"{self.tag} nydusd did not exit cleanly")

    def crash_and_recover(self, commit: str, base: str) -> float:
        started = time.perf_counter()
        self.fc_process.kill()
        self.fc_process.wait(timeout=15)
        self.nydusd_process.kill()
        self.nydusd_process.wait(timeout=15)
        sidecar = GateSidecar(str(self.directory), "recovery")
        try:
            sidecar.start()
            self.owner.track(sidecar.process)
            if self.sampler is not None:
                self.sampler.register("authority", sidecar.process)
            client = RepoClient(sidecar.socket, timeout=60.0)
            client.workspace_attach("recovered", branch="main")
            require(client.status("recovered")["head"] == commit, "guest crash lost the checkpoint commit")
            details = client.show(commit)
            require(details["commit"]["commit"]["parents"] == [base], "guest commit has wrong parent after crash")
            paths = {entry["path"] for entry in details["entries"]}
            require(f"/agents/agent-{self.index}.txt" in paths, "guest commit lost its unique file")
            client.checkpoint()
            client.gc()
            sidecar.shutdown()
        finally:
            sidecar.shutdown()
        return milliseconds(started)

    def finish_final(self) -> None:
        text = wait_for_marker(self.guest_log, f"{self.marker}_DONE", self.fc_process)
        require(f"{self.marker}_FAIL" not in text, f"final guest content mismatch: {text[-4000:]}")
        require(f"{self.marker}_MOUNT_OK" in text, "final guest did not mount virtiofs")
        expected_count = len(self.expected or {}) + len(self.expected_digests or {})
        require(expected_count > 0, "final verifier requires expected content")
        require(
            text.count(f"{self.marker}_OK ") == expected_count,
            f"final guest did not verify every expected file: {text[-4000:]}",
        )
        self.fc_process.wait(timeout=30)
        self.nydusd_process.terminate()
        require(self.nydusd_process.wait(timeout=30) == 0, "final nydusd did not exit cleanly")

    def close(self) -> None:
        for process in (self.fc_process, self.nydusd_process):
            if process is not None and process.poll() is None:
                process.kill()
        for process in (self.fc_process, self.nydusd_process):
            if process is not None:
                try:
                    process.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    pass
        for socket_path in (self.fc_socket, self.api_socket, self.vhost_socket):
            try:
                os.unlink(socket_path)
            except FileNotFoundError:
                pass
        if self.fifo_fd is not None:
            os.close(self.fifo_fd)
            self.fifo_fd = None
        for handle in self._handles:
            try:
                handle.close()
            except OSError:
                pass
        self._handles = []


def run_agent(
    index: int,
    case_dir: Path,
    fixture: Path,
    nydusd: Path,
    firecracker: Path,
    owner: ProcessOwner,
    sampler: ResourceSampler,
    base: str,
    run_id: str,
    effect: dict | None = None,
) -> dict:
    directory = case_dir / "agents" / f"agent-{index}"
    sandbox = Sandbox(
        f"agent-{index}", directory, fixture, nydusd, firecracker, owner, sampler, run_id, index=index, effect=effect
    )
    try:
        prepared = time.perf_counter()
        sandbox.prepare()
        prepare_ms = milliseconds(prepared)
        sandbox.start()
        sandbox.wait_writes()
        commit, checkpoint_ms = sandbox.checkpoint(base)
        recovery_ms = None
        if index == 0:
            recovery_ms = sandbox.crash_and_recover(commit, base)
        else:
            sandbox.finish_clean()
        return {
            "index": index,
            "commit": commit,
            "fc_pid": sandbox.fc_process.pid,
            "nydusd_pid": sandbox.nydusd_process.pid,
            "store": str(directory / "store"),
            "prepare_ms": prepare_ms,
            "boot_to_mount_ms": sandbox.boot_ms,
            "boot_to_writes_ms": sandbox.writes_ms,
            "checkpoint_ms": checkpoint_ms,
            "sigkill_recovery_ms": recovery_ms,
            "clean_shutdown": index != 0,
            "sigkill_after_checkpoint": index == 0,
        }
    finally:
        sandbox.close()


def prepare_final_store(
    integration_store: Path,
    head: str,
    directory: Path,
    owner: ProcessOwner,
    sampler: ResourceSampler | None = None,
) -> None:
    prepare_child(integration_store, head, directory, owner, sampler)


def run_case(
    count: int,
    case_dir: Path,
    fixture: Path,
    nydusd: Path,
    firecracker: Path,
    run_id: str,
    real_workload: dict | None = None,
) -> dict:
    case_dir.mkdir(parents=True, exist_ok=True)
    if real_workload is not None:
        require(count == 3, "the real-workload mixed cell requires exactly three guests")
        require(
            set(real_workload["effects"]) == {"main", "a", "b", "c"},
            "real workload must provide main/A/B/C effects",
        )
        sys.path.insert(0, str(REPO_ROOT / "benchmarks/trajectory-gen"))
        from collaboration_replay import apply_real_effect, host_effect_path, step_digest
    owner = ProcessOwner()
    integration_dir = case_dir / "integration"
    integration_root = integration_dir / "root"
    integration_dir.mkdir(parents=True, exist_ok=True)
    authority = GateSidecar(str(integration_dir), "authority-a")
    sampler = ResourceSampler()
    try:
        authority.start()
        owner.track(authority.process)
        client = RepoClient(authority.socket, timeout=120.0)
        client.workspace_create("main-host", "main", root=str(integration_root))
        if real_workload is not None:
            for item in real_workload["base_files"]:
                _, target = host_effect_path(integration_root, item)
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(base64.b64decode(item["content_b64"]))
                require(
                    hashlib.sha256(target.read_bytes()).hexdigest() == item["sha256"],
                    f"real base file digest mismatch: {item['path']}",
                )
        write_host_file(str(integration_root), "/base.txt", "base-v1")
        write_host_file(str(integration_root), "/shared.txt", "shared-base")
        base = client.commit("main-host", agent="p147", task="seed", turn=1)["commit"]
        client.checkpoint()

        prepare_started = time.perf_counter()
        with ThreadPoolExecutor(max_workers=count) as pool:
            list(
                pool.map(
                    lambda index: prepare_child(
                        integration_dir / "store", base, case_dir / "agents" / f"agent-{index}", owner
                    ),
                    range(count),
                )
            )
        prepare_ms = milliseconds(prepare_started)

        sampler.register("authority", authority.process)
        sampler.start()
        sandbox_started = time.perf_counter()
        with ThreadPoolExecutor(max_workers=count) as pool:
            futures = [
                pool.submit(
                    run_agent,
                    index,
                    case_dir,
                    fixture,
                    nydusd,
                    firecracker,
                    owner,
                    sampler,
                    base,
                    run_id,
                    effect=(
                        None if real_workload is None
                        else real_workload["effects"][("a", "b", "c")[index]]
                    ),
                )
                for index in range(count)
            ]
            agents = [future.result() for future in futures]
        sandbox_wall_ms = milliseconds(sandbox_started)

        main_digest = None
        if real_workload is not None:
            main_digest = apply_real_effect(integration_root, real_workload["effects"]["main"])
        else:
            write_host_file(str(integration_root), "/shared.txt", f"shared-main-{run_id}")
        write_host_file(str(integration_root), "/main.txt", f"main-{run_id}")
        target = client.commit(
            "main-host",
            agent="p149-real-workload" if real_workload is not None else "p147",
            task="main-advance",
            turn=2,
        )["commit"]
        client.checkpoint()
        client.workspace_detach("main-host")
        client.workspace_attach("main-api", branch="main")
        sources = []
        for agent in agents:
            remote = f"remotes/sandboxes/agent-{agent['index']}/main"
            fetched = client.call(
                "fetch",
                source_store=agent["store"],
                source_ref="main",
                remote_ref=remote,
                source_parents=[],
            )
            require(fetched["commit"] == agent["commit"], f"integration fetched wrong agent {agent['index']} commit")
            details = client.show(agent["commit"])
            require(details["commit"]["commit"]["parents"] == [base], f"agent {agent['index']} parent diverged")
            sources.append(remote)

        operation_id = f"{'p149' if real_workload is not None else 'p147'}-{run_id}-{count}"
        fan_started = time.perf_counter()
        report = client.fan_in(
            "main-api",
            operation_id,
            sources,
            continue_on_conflict=True,
            agent="p147",
            task="real-sandbox-fan-in",
        )
        fan_in_ms = milliseconds(fan_started)
        expected_conflicts = 1 if real_workload is not None else 2
        require(report["status"] == "CompletedWithIssues", f"expected sandbox conflicts: {report}")
        conflicts = [step for step in report["steps"] if "Conflicted" in step["status"]]
        require(len(conflicts) == expected_conflicts, f"expected {expected_conflicts} conflicts, got {len(conflicts)}")

        authority.kill9()
        recovery_started = time.perf_counter()
        authority = GateSidecar(str(integration_dir), "authority-b")
        authority.start()
        owner.track(authority.process)
        sampler.register("authority", authority.process)
        client = RepoClient(authority.socket, timeout=120.0)
        client.workspace_attach("main-api", branch="main")
        require(client.fan_in_status(operation_id) == report, "authority crash changed the durable fan-in report")
        final = resolve_fan_in(client, operation_id, report, count)
        authority_recovery_ms = milliseconds(recovery_started)
        require(final["status"] == "Complete", f"final fan-in is not complete: {final}")
        require(all("Integrated" in step["status"] for step in final["steps"]), "fan-in has an unintegrated step")
        require(final["initial_head"] == target, "fan-in started from the wrong integration head")
        write_json(case_dir / "fan-in-initial.json", report)
        write_json(case_dir / "fan-in-final.json", final)
        integrated_by_commit = {}
        for agent, step in zip(agents, final["steps"], strict=True):
            require(step["source_commit"] == agent["commit"], "fan-in changed a pinned source commit")
            integrated = step["status"]["Integrated"]
            details = client.show(integrated["commit"])
            parents = details["commit"]["commit"]["parents"]
            require(
                len(parents) == 2 and agent["commit"] in parents,
                f"agent {agent['index']} integration has wrong parents: {parents}",
            )
            integrated_by_commit[integrated["commit"]] = (agent, parents)
        chain = []
        current = final["final_head"]
        for _ in range(count + 1):
            if current == target:
                break
            require(current in integrated_by_commit, f"integration parent {current} is not in the report")
            agent, parents = integrated_by_commit[current]
            chain.append(current)
            if parents[0] == agent["commit"]:
                current = parents[1]
            elif parents[1] == agent["commit"]:
                current = parents[0]
            else:
                raise GateError(f"source parent disappeared from {current}: {parents}")
        require(current == target, "integrated parent chain does not reach the target head")
        require(len(chain) == count, "integrated parent chain skipped a reported merge")
        require(len(integrated_by_commit) == count, "integrated commits are not unique")
        require(set(chain) == set(integrated_by_commit), "integration chain does not cover the report")
        client.checkpoint()
        client.gc()
        head = client.status("main-api")["head"]
        require(head == final["final_head"], "workspace head differs from the verified integration chain")
        history = {entry["id"] for entry in client.log("main-api", limit=4 * count + 20)}
        required_history = {base, target, head, *(agent["commit"] for agent in agents)}
        require(required_history <= history, f"final history lost commits: {required_history - history}")

        expected = {
            "/base.txt": "base-v1",
            "/shared.txt": "shared-base" if real_workload is not None else f"shared-agent-1-{run_id}",
            "/main.txt": f"main-{run_id}",
        }
        expected_digests = None
        if real_workload is not None:
            expected_digests = {}
            for role, digest in (
                ("b", step_digest(real_workload["effects"]["b"])),
                ("c", step_digest(real_workload["effects"]["c"])),
                ("main", main_digest),
            ):
                path = real_workload["effects"][role]["path"].removeprefix("/testbed")
                expected_digests[path] = digest
        for index in range(count):
            expected[f"/agents/agent-{index}.txt"] = f"agent-{index}-{run_id}"
        final_dir = case_dir / "final"
        prepare_final_store(integration_dir / "store", head, final_dir, owner, sampler)
        final_sandbox = Sandbox(
            "final",
            final_dir,
            fixture,
            nydusd,
            firecracker,
            owner,
            sampler,
            run_id,
            expected=expected,
            expected_digests=expected_digests,
        )
        try:
            final_sandbox.prepare()
            final_sandbox.start()
            final_sandbox.finish_final()
        finally:
            final_sandbox.close()

        resource = sampler.finish()
        authority.shutdown()
        owner.assert_exited()
        result = {
            "sandboxes": count,
            "base": base,
            "target": target,
            "final_head": head,
            "operation_id": operation_id,
            "conflicted_sources": len(conflicts),
            "agents": agents,
            "prepare_ms": prepare_ms,
            "sandbox_wall_ms": sandbox_wall_ms,
            "fan_in_ms": fan_in_ms,
            "authority_recovery_including_continue_ms": authority_recovery_ms,
            "resources": resource,
            "final_guest_verified_files": len(expected) + len(expected_digests or {}),
            "history_verified_commits": sorted(required_history),
        }
        if real_workload is not None:
            result["real_workload"] = {
                "instance": real_workload["info"]["instance"],
                "model": real_workload["info"]["model"],
                "session_id": real_workload["info"]["session_id"],
                "live_llm_calls": 0,
                "natural_multi_agent_trace": False,
                "topology": "real single-agent LLM effects; derived sandbox branches",
                "effects": {
                    role: {
                        key: real_workload["effects"][role].get(key)
                        for key in ("orig", "path", "turn", "tool_call")
                    }
                    for role in ("main", "a", "b", "c")
                },
                "verified_final_digests": expected_digests,
            }
        write_json(case_dir / "result.json", result)
        return result
    finally:
        try:
            sampler.finish()
        finally:
            owner.cleanup()
            try:
                authority.shutdown()
            finally:
                owner.cleanup()


def preflight(fixture: Path, nydusd: Path, firecracker: Path) -> None:
    require(os.path.exists("/dev/kvm") and os.access("/dev/kvm", os.R_OK | os.W_OK), "/dev/kvm is not read/write")
    for path in (
        fixture / "vmlinuz",
        fixture / "boot.rafs",
        fixture / "irfs2" / "bin" / "busybox",
        fixture / "irfs2" / "lib" / "modules" / "virtiofs.ko",
        fixture / "rootfs" / "p0probe",
    ):
        require(path.exists(), f"missing fixture {path}")
    require((fixture / "blobs").is_dir(), f"missing fixture {fixture / 'blobs'}")
    require(any((fixture / "blobs").iterdir()), f"empty fixture {fixture / 'blobs'}")
    require(nydusd.is_file() and os.access(nydusd, os.X_OK), f"missing executable {nydusd}")
    require(firecracker.is_file() and os.access(firecracker, os.X_OK), f"missing executable {firecracker}")
    for tool in ("cpio", "gzip"):
        require(shutil.which(tool) is not None, f"missing tool {tool}")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--counts", default=os.environ.get("AGENTVFS_SANDBOX_COUNTS", "2,4,8"))
    parser.add_argument("--fixture", type=Path, default=Path(os.environ.get("P0", "/tmp/p0")))
    target_root = Path(os.environ.get("CARGO_TARGET_DIR", REPO_ROOT / "target"))
    if "AGENTVFS_FC_BIN" in os.environ:
        firecracker_default = Path(os.environ["AGENTVFS_FC_BIN"])
    elif "CARGO_TARGET_DIR" in os.environ:
        firecracker_default = target_root / "debug/firecracker"
    else:
        firecracker_default = REPO_ROOT / "thirdparty/firecracker/build/cargo_target/debug/firecracker"
    parser.add_argument(
        "--nydusd",
        type=Path,
        default=Path(os.environ.get("AGENTVFS_NYDUSD_BIN", target_root / "debug/nydusd")),
    )
    parser.add_argument(
        "--firecracker",
        type=Path,
        default=firecracker_default,
    )
    args = parser.parse_args()
    counts = [int(value) for value in args.counts.split(",") if value]
    if not counts or any(value < 2 for value in counts):
        parser.error("sandbox counts must be integers >= 2")
    try:
        preflight(args.fixture, args.nydusd, args.firecracker)
    except GateError as error:
        print(f"GATE38_SKIP {error}", flush=True)
        return 2

    args.out.mkdir(parents=True, exist_ok=True)
    run_dir = Path(tempfile.mkdtemp(prefix="p147-", dir=args.out))
    run_id = f"{os.getpid()}-{int(time.time() * 1000)}"
    results = []
    try:
        for count in counts:
            print(f"GATE38_RUN sandboxes={count} run_dir={run_dir}", flush=True)
            result = run_case(count, run_dir / f"case-{count}", args.fixture, args.nydusd, args.firecracker, run_id)
            results.append(result)
            print(json.dumps({"sandbox_scale": result}, sort_keys=True), flush=True)
            print(f"GATE38_CASE_PASS sandboxes={count}", flush=True)
        summary = {
            "counts": counts,
            "run_dir": str(run_dir),
            "results": results,
            "scope": "real concurrent Firecracker/KVM guests, independent stores, no external LLM or hard RSS bound",
        }
        write_json(run_dir / "summary.json", summary)
        print(f"GATE38_SANDBOX_SCALE_PASS counts={','.join(map(str, counts))} artifacts={run_dir}", flush=True)
        return 0
    except Exception as error:
        write_json(run_dir / "failure.json", {"error": str(error), "traceback": traceback.format_exc()})
        print(f"GATE38_FAIL {error}; artifacts={run_dir}", file=sys.stderr, flush=True)
        traceback.print_exc()
        return 1


if __name__ == "__main__":
    sys.exit(main())
