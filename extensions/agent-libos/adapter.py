"""Thin typed adapter over the agentvfs workspace lifecycle and control socket.

agentvfs (ContextFS) exposes a per-workspace FUSE mount plus an AF_UNIX
SOCK_STREAM control socket speaking one-line-in / one-JSON-line-out. This
adapter wraps both so a Python host can embed a checkpointable workspace
without shelling out to agentvfs-ctl per verb.

Lives in the ContextFS repo (extensions/agent-libos) because it drives the
real daemon; the trusted Runtime Module that upstream Agent-libOS consumes
is self-contained under thirdparty/Agent-libOS/modules/agentvfs/.
"""

from __future__ import annotations

import json
import os
import shutil
import socket
import subprocess
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any


def default_agentvfs_bin() -> Path:
    """Resolve the agentvfs CLI: $AGENTVFS_BIN, then PATH, then <repo>/build."""
    env = os.environ.get("AGENTVFS_BIN")
    if env:
        return Path(env)
    found = shutil.which("agentvfs")
    if found:
        return Path(found)
    return Path(__file__).resolve().parents[2] / "build" / "agentvfs"


class AgentVfsError(RuntimeError):
    """Workspace lifecycle failure (init/start/stop)."""


class CtlError(AgentVfsError):
    """Control-socket request returned {"ok": false} or an unreadable reply."""

    def __init__(self, line: str, response: dict[str, Any]) -> None:
        super().__init__(
            f"agentvfs ctl {line!r} failed: {response.get('error', response)}"
        )
        self.line = line
        self.response = response


def runtime_root() -> Path:
    """Directory holding one subdirectory per agentvfs workspace.

    Mirrors default_workspace_root() in agentvfs src/cas/workspace_cli.cpp:
    $XDG_RUNTIME_DIR/agentvfs when set, else /tmp/agentvfs-<uid>.
    """
    xdg = os.environ.get("XDG_RUNTIME_DIR")
    if xdg:
        return Path(xdg) / "agentvfs"
    return Path(f"/tmp/agentvfs-{os.getuid()}")


def _parse_key_values(text: str) -> dict[str, str]:
    fields: dict[str, str] = {}
    for raw in text.splitlines():
        line = raw.strip()
        key, sep, value = line.partition("=")
        if sep and key and " " not in key:
            fields[key] = value
    return fields


@dataclass
class AgentVfsWorkspace:
    """One agentvfs workspace: seeded source, FUSE mount, control socket."""

    name: str
    source_dir: Path
    agentvfs_bin: Path = field(default_factory=default_agentvfs_bin)
    mount: Path | None = None
    socket: Path | None = None
    store: Path | None = None
    log: Path | None = None
    _started: bool = field(default=False, init=False, repr=False)

    def __post_init__(self) -> None:
        self.source_dir = Path(self.source_dir).resolve()

    @property
    def session_path(self) -> Path:
        return runtime_root() / self.name / "session.json"

    def _run(self, *args: str, timeout: float = 120.0) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [str(self.agentvfs_bin), *args],
            capture_output=True,
            text=True,
            timeout=timeout,
        )

    def start(self) -> AgentVfsWorkspace:
        init = self._run("workspace", "init", self.name, "--from", str(self.source_dir))
        if init.returncode != 0 and "already exists" not in init.stdout + init.stderr:
            raise AgentVfsError(f"workspace init failed: {init.stdout}{init.stderr}")
        started = self._run("workspace", "start", self.name)
        if started.returncode != 0:
            raise AgentVfsError(f"workspace start failed: {started.stdout}{started.stderr}")
        self._load_fields(_parse_key_values(started.stdout))
        self._started = True
        return self

    def _load_fields(self, fallback: dict[str, str]) -> None:
        record: dict[str, Any] = {}
        try:
            record = json.loads(self.session_path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            record = {}
        merged = {**fallback, **{k: v for k, v in record.items() if v}}
        missing = [key for key in ("mount", "socket", "store") if not merged.get(key)]
        if missing:
            raise AgentVfsError(
                f"workspace {self.name} did not report {missing}; "
                f"session={self.session_path}"
            )
        self.mount = Path(str(merged["mount"]))
        self.socket = Path(str(merged["socket"]))
        self.store = Path(str(merged["store"]))
        if merged.get("log"):
            self.log = Path(str(merged["log"]))

    def stop(self) -> None:
        """Best-effort stop without checkpointing; never raises."""
        if not self._started:
            return
        try:
            self._run("workspace", "stop", self.name, "--no-checkpoint")
        except (subprocess.TimeoutExpired, OSError) as exc:
            print(f"warning: workspace stop {self.name} failed: {exc}")

    def remove(self) -> None:
        """Best-effort removal of the stopped workspace directory; never raises."""
        if self.mount is not None and os.path.ismount(self.mount):
            print(f"warning: workspace {self.name} still mounted; keeping directory")
            return
        shutil.rmtree(runtime_root() / self.name, ignore_errors=True)

    def ctl(self, line: str, timeout: float = 30.0) -> dict[str, Any]:
        """Send one newline-delimited request; return the parsed JSON reply."""
        if self.socket is None:
            raise AgentVfsError("workspace not started; call start() first")
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
            sock.settimeout(timeout)
            sock.connect(str(self.socket))
            sock.sendall((line + "\n").encode())
            buffer = bytearray()
            while not buffer.endswith(b"\n"):
                chunk = sock.recv(4096)
                if not chunk:
                    break
                buffer += chunk
        text = bytes(buffer).decode(errors="replace").strip()
        if not text:
            raise CtlError(line, {"error": "empty response"})
        try:
            response = json.loads(text)
        except ValueError as exc:
            raise CtlError(line, {"error": f"invalid JSON reply: {text!r}"}) from exc
        if not response.get("ok"):
            raise CtlError(line, response)
        return response

    def status(self) -> dict[str, Any]:
        return self.ctl("status")

    def checkpoint(self, label: str) -> str:
        """Snapshot the working tree; return the commit hash."""
        return str(self.ctl(f"checkpoint {label}")["commit"])

    def rollback(self, target: str) -> str:
        """Restore the working tree to a label or commit hash; return the hash."""
        return str(self.ctl(f"rollback {target}")["rolled_back_to"])

    def __enter__(self) -> AgentVfsWorkspace:
        return self if self._started else self.start()

    def __exit__(self, *_exc: object) -> None:
        self.stop()
