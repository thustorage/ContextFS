"""E2E smoke: paired checkpoint/rollback through the agentvfs Runtime Module.

Real daemon, real FUSE mount, real CheckpointManager. Flow: paired checkpoint
via tool -> mutate FS + libOS object -> paired rollback via tool (expect
pending_host_restore: model-context has no checkpoint admin authority) ->
Host completes the libOS restore with the returned id -> assert both planes
restored.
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

from agent_libos import CapabilityRight, ObjectMetadata, ObjectType, Runtime
from agent_libos.config import AgentLibOSConfig
from agent_libos.models import ObjectPatch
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
    source = Path(tempfile.mkdtemp(prefix="avfs-pair-smoke-src-"))
    (source / "seed.txt").write_text("seed", encoding="utf-8")
    name = f"libos-pairsmoke-{uuid4().hex[:8]}"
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
        print(f"PASS: runtime open with module bound to workspace {name}")

        pid = runtime.process.spawn(
            image="agentvfs-agent:v0",
            goal="paired smoke",
            capabilities=[{"resource": f"agentvfs:{name}", "rights": ["read", "write", "admin"]}],
        )
        runtime.filesystem.grant_workspace(
            pid, [CapabilityRight.READ, CapabilityRight.WRITE, CapabilityRight.DELETE]
        )
        note = runtime.memory.create_object(
            pid, ObjectType.PLAN, {"plan": PLAN_V1, "version": 1},
            ObjectMetadata(title="paired smoke note"), immutable=False,
            name="pairsmoke.note",
        )
        runtime.filesystem.write_text(pid, "plan.txt", PLAN_V1)
        print(f"PASS: seeded FS state and libOS object ({note.oid}) through primitives")

        checkpoint = runtime.tools.call(
            pid, "agentvfs_checkpoint", {"label": "c1", "pair_libos": True, "reason": "paired smoke"}
        )
        assert checkpoint.ok, checkpoint.error
        commit = checkpoint.payload["commit"]
        ckpt_id = checkpoint.payload["libos_checkpoint_id"]
        inspected = runtime.checkpoint.inspect(ckpt_id, actor=pid)
        assert inspected["checkpoint"]["metadata"]["agentvfs_commit"] == commit
        print(f"PASS: paired checkpoint via tool -> commit {commit[:16]}... / libOS {ckpt_id} (metadata pairs them)")

        runtime.filesystem.write_text(pid, "plan.txt", PLAN_V2, overwrite=True)
        runtime.filesystem.delete_file(pid, "seed.txt")
        runtime.memory.update_object(pid, note, ObjectPatch(payload={"plan": PLAN_V2, "version": 2}))
        assert runtime.memory.get_object_by_name(pid, "pairsmoke.note").payload["version"] == 2
        print("PASS: mutated both planes (FS overwrite+delete, object v2)")

        rollback = runtime.tools.call(
            pid, "agentvfs_rollback", {"target": "c1", "pair_libos": True, "libos_checkpoint_id": ckpt_id}
        )
        assert rollback.ok, rollback.error
        assert rollback.payload["rolled_back_to"] == commit
        assert rollback.payload["libos_restore"] == "pending_host_restore"
        assert rollback.payload["libos_restore_hint"]
        assert runtime.filesystem.read_text(pid, "plan.txt").content == PLAN_V1
        assert runtime.filesystem.read_text(pid, "seed.txt").content == "seed"
        print(f"PASS: paired rollback via tool -> FS restored to {commit[:16]}...; libOS restore reported '{rollback.payload['libos_restore']}' with Host hint")

        restored = runtime.checkpoint.restore("smoke-host", ckpt_id, require_capability=False)
        assert restored["status"] == "restored"
        assert runtime.memory.get_object_by_name(pid, "pairsmoke.note").payload == {"plan": PLAN_V1, "version": 1}
        print(f"PASS: Host completed the paired libOS restore {ckpt_id} -> object payload back to v1; two planes consistent")

        audit_actions = [r.action for r in runtime.audit.trace()]
        assert "module.agentvfs.libos_restore_pending" in audit_actions
        print("PASS: pending-restore handoff audited (module.agentvfs.libos_restore_pending)")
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
