"""E2E smoke: real agentvfs daemon + agentvfs Runtime Module driven as a Host.

Starts a real workspace with the built agentvfs binary, opens a Runtime whose
substrate root IS the FUSE mount and whose `agentvfs` binding names the
workspace, spawns an agentvfs-agent:v0 process, and drives the module tools
through ToolBroker: checkpoint -> mutate via libOS FS primitives -> rollback ->
verify restore. Then prints module rows for CLI inspection.
"""

from __future__ import annotations

import hashlib
import os
import shutil
import sys
import tempfile
import time
from pathlib import Path
from uuid import uuid4

from agent_libos import CapabilityRight, Runtime
from agent_libos.config import AgentLibOSConfig
from agent_libos.substrate import LocalResourceProviderSubstrate

from adapter import AgentVfsWorkspace

REPO = Path(
    os.environ.get("AGENT_LIBOS_REPO")
    or Path(__file__).resolve().parents[2] / "thirdparty" / "Agent-libOS"
)
PLAN_V1 = "smoke plan v1\n"
PLAN_V2 = "smoke plan v2 - mutated\n"


def close_runtime(runtime: Runtime) -> None:
    deadline = time.monotonic() + 15.0
    result = runtime.close()
    while not result.get("ok") and time.monotonic() < deadline:
        time.sleep(0.01)
        result = runtime.close()
    assert result.get("ok"), result


def trust_key() -> str:
    manifest = REPO / "modules" / "agentvfs" / "module.yaml"
    source_sha = next(
        line.split(":", 1)[1].strip()
        for line in manifest.read_text().splitlines()
        if line.startswith("sha256:")
    )
    manifest_sha = hashlib.sha256(manifest.read_bytes()).hexdigest()
    return f"agent-libos-agentvfs:v0:{manifest_sha}:{source_sha}"


def main() -> int:
    source = Path(tempfile.mkdtemp(prefix="avfs-mod-smoke-src-"))
    (source / "seed.txt").write_text("seed", encoding="utf-8")
    name = f"libos-modsmoke-{uuid4().hex[:8]}"
    ws = AgentVfsWorkspace(name=name, source_dir=source)
    ws.start()
    runtime: Runtime | None = None
    try:
        assert ws.mount is not None
        substrate = LocalResourceProviderSubstrate(ws.mount)
        substrate.agentvfs = {"workspace": name}
        runtime = Runtime.open(
            "local",
            substrate=substrate,
            config=AgentLibOSConfig(),
            module_manifests=(str(REPO / "modules" / "agentvfs" / "module.yaml"),),
            trusted_modules=(trust_key(),),
        )
        print(f"PASS: runtime open with module bound to workspace {name} (mount={ws.mount})")

        pid = runtime.process.spawn(
            image="agentvfs-agent:v0",
            goal="agentvfs module smoke",
            capabilities=[{"resource": f"agentvfs:{name}", "rights": ["read", "write", "admin"]}],
        )
        print(f"PASS: spawned {pid} from module image agentvfs-agent:v0")

        runtime.filesystem.grant_workspace(
            pid, [CapabilityRight.READ, CapabilityRight.WRITE, CapabilityRight.DELETE]
        )
        runtime.filesystem.write_text(pid, "plan.txt", PLAN_V1)
        assert runtime.filesystem.read_text(pid, "plan.txt").content == PLAN_V1
        print("PASS: wrote plan.txt through libOS FS primitives on the mount")

        checkpoint = runtime.tools.call(pid, "agentvfs_checkpoint", {"label": "c1"})
        assert checkpoint.ok, checkpoint.error
        commit = checkpoint.payload["commit"]
        print(f"PASS: agentvfs_checkpoint via tool -> commit {commit[:16]}...")

        runtime.filesystem.write_text(pid, "plan.txt", PLAN_V2, overwrite=True)
        runtime.filesystem.delete_file(pid, "seed.txt")
        assert runtime.filesystem.read_text(pid, "plan.txt").content == PLAN_V2
        print("PASS: mutated plan.txt and deleted seed.txt via libOS primitives")

        rollback = runtime.tools.call(pid, "agentvfs_rollback", {"target": "c1"})
        assert rollback.ok, rollback.error
        assert rollback.payload["rolled_back_to"] == commit, rollback.payload
        assert runtime.filesystem.read_text(pid, "plan.txt").content == PLAN_V1
        assert runtime.filesystem.read_text(pid, "seed.txt").content == "seed"
        print(f"PASS: agentvfs_rollback via tool -> {rollback.payload['rolled_back_to'][:16]}...; plan.txt and seed.txt restored")

        status = runtime.tools.call(pid, "agentvfs_status", {})
        assert status.ok, status.error
        assert status.payload["workspace"] == name
        assert status.payload["commit"] == commit
        print(f"PASS: agentvfs_status via tool -> workspace={status.payload['workspace']} commit={status.payload['commit'][:16]}... branch={status.payload['branch']}")

        denied_probe = runtime.process.spawn(
            image="agentvfs-agent:v0",
            goal="agentvfs module smoke - unprivileged probe",
        )
        denied = runtime.tools.call(denied_probe, "agentvfs_rollback", {"target": "c1"})
        assert not denied.ok
        print(f"PASS: unprivileged process rollback denied via tool -> {denied.error}")

        audit_actions = [r.action for r in runtime.audit.trace()]
        for expected in (
            "module.agentvfs.status",
            "module.agentvfs.checkpoint",
            "module.agentvfs.rollback",
        ):
            assert expected in audit_actions, expected
        print("PASS: audit rows recorded for all three module operations")
    finally:
        if runtime is not None:
            close_runtime(runtime)
            print("PASS: runtime closed")
        ws.stop()
        ws.remove()
        shutil.rmtree(source, ignore_errors=True)
        print("PASS: workspace stopped and removed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
