"""End-to-end PoC: Agent-libOS on an agentvfs FUSE mount, with paired checkpoint/restore.

Proves, without touching libOS core, that:
  1. Runtime.open over LocalResourceProviderSubstrate(mount) works unchanged
     on a FUSE filesystem.
  2. Capability-gated write/read/delete primitives operate on the mount.
  3. A paired restore returns the agent to one consistent pre-mutation state:
     agentvfs rollback undoes the filesystem effects that libOS classifies as
     IRREVERSIBLE (and only reports under its report_only restore policy),
     while the libOS checkpoint restore undoes its own SQL/object state
     (object payload reverted, post-checkpoint object released).

Run: cd thirdparty/Agent-libOS && uv run python ../../extensions/agent-libos/demo.py
"""

from __future__ import annotations

import json
import shutil
import sys
import tempfile
import time
from pathlib import Path
from uuid import uuid4

from agent_libos import CapabilityRight, ObjectMetadata, ObjectType, Runtime
from agent_libos.models import ObjectPatch
from agent_libos.models.exceptions import NotFound
from agent_libos.substrate import LocalResourceProviderSubstrate

from adapter import AgentVfsWorkspace

RESTORE_ACTOR = "agentvfs-poc-host"
PLAN_V1 = "step 1: reproduce\nstep 2: fix\n"
PLAN_V2 = "step 1: reproduce\nstep 2: fix\nstep 3: refactor everything\n"


def close_runtime(runtime: Runtime, *, timeout_s: float = 15.0) -> dict[str, object]:
    """Retry the deliberately deferred shutdown until ownership is released."""
    deadline = time.monotonic() + timeout_s
    result = runtime.close()
    while not result.get("ok") and time.monotonic() < deadline:
        time.sleep(0.01)
        result = runtime.close()
    if not result.get("ok"):
        raise AssertionError(f"runtime did not close before deadline: {result}")
    return result


def main() -> int:
    source = Path(tempfile.mkdtemp(prefix="agentvfs-libos-src-"))
    (source / "seed_a.txt").write_text("alpha seed", encoding="utf-8")
    (source / "seed_b.txt").write_text("bravo seed", encoding="utf-8")
    print(f"stage 1  PASS: seeded source dir {source}")

    name = f"libos-poc-{uuid4().hex[:12]}"
    runtime: Runtime | None = None
    ws: AgentVfsWorkspace | None = None
    try:
        ws = AgentVfsWorkspace(name=name, source_dir=source)
        ws.start()
        assert ws.mount is not None
        seeded = sorted(p.name for p in ws.mount.iterdir())
        assert seeded == ["seed_a.txt", "seed_b.txt"], seeded
        print(f"stage 2  PASS: workspace {name} mounted at {ws.mount} (socket {ws.socket})")

        runtime = Runtime.open("local", substrate=LocalResourceProviderSubstrate(ws.mount))
        print(f"stage 3  PASS: Runtime.open over FUSE mount (workspace_root={runtime.workspace_root}, store=ephemeral :memory:)")

        pid = runtime.process.spawn(
            image=runtime.config.runtime.coding_image_id,
            goal="demo: exercise agentvfs-backed filesystem primitives",
        )
        runtime.filesystem.grant_workspace(
            pid,
            [CapabilityRight.READ, CapabilityRight.WRITE, CapabilityRight.DELETE],
        )
        print(f"stage 4  PASS: spawned process {pid} and granted workspace read/write/delete")

        written = runtime.filesystem.write_text(pid, "plan.txt", PLAN_V1)
        assert written.created, written
        read_back = runtime.filesystem.read_text(pid, "plan.txt")
        assert read_back.content == PLAN_V1, read_back
        seed_read = runtime.filesystem.read_text(pid, "seed_a.txt")
        assert seed_read.content == "alpha seed", seed_read
        print("stage 5  PASS: capability-gated write/read through libOS primitives on the mount")

        note = runtime.memory.create_object(
            pid,
            ObjectType.PLAN,
            {"plan": PLAN_V1, "version": 1},
            ObjectMetadata(title="agentvfs PoC plan note"),
            immutable=False,
            name="agentvfs.poc.plan",
        )
        print(f"stage 6  PASS: libOS object state created pre-checkpoint ({note.oid}, payload version 1)")

        agentvfs_commit = ws.checkpoint("c1")
        libos_checkpoint_id = runtime.checkpoint.checkpoint(pid, "paired with agentvfs checkpoint c1")
        print(f"stage 7  PASS: paired checkpoint — agentvfs commit {agentvfs_commit[:16]}... / libOS checkpoint {libos_checkpoint_id}")

        runtime.filesystem.write_text(pid, "plan.txt", PLAN_V2, overwrite=True)
        runtime.filesystem.delete_file(pid, "seed_b.txt")
        runtime.memory.update_object(
            pid, note, ObjectPatch(payload={"plan": PLAN_V2, "version": 2}),
        )
        runtime.memory.create_object(
            pid, ObjectType.OBSERVATION, {"note": "post-checkpoint ghost"},
            ObjectMetadata(title="agentvfs PoC ghost"), name="agentvfs.poc.ghost",
        )
        assert runtime.filesystem.read_text(pid, "plan.txt").content == PLAN_V2
        assert runtime.memory.get_object_by_name(pid, "agentvfs.poc.plan").payload["version"] == 2
        try:
            runtime.filesystem.read_text(pid, "seed_b.txt")
            raise AssertionError("seed_b.txt should be deleted before rollback")
        except NotFound:
            pass
        print("stage 8  PASS: mutated FS (overwrite + delete) and libOS state (object v2 + ghost object)")

        rolled_to = ws.rollback("c1")
        restore_result = runtime.checkpoint.restore(
            RESTORE_ACTOR, libos_checkpoint_id, require_capability=False,
        )
        assert rolled_to == agentvfs_commit, (rolled_to, agentvfs_commit)
        assert runtime.filesystem.read_text(pid, "plan.txt").content == PLAN_V1
        assert runtime.filesystem.read_text(pid, "seed_b.txt").content == "bravo seed"
        assert (
            runtime.memory.get_object_by_name(pid, "agentvfs.poc.plan").payload
            == {"plan": PLAN_V1, "version": 1}
        )
        try:
            runtime.memory.get_object_by_name(pid, "agentvfs.poc.ghost")
            raise AssertionError("post-checkpoint ghost object should be released by restore")
        except NotFound:
            pass
        effects = restore_result["external_effects_since_checkpoint"]
        summary = restore_result["external_effect_summary"]
        fs_mutations = [
            effect for effect in effects
            if effect.get("provider") == "filesystem" and effect.get("state_mutation")
        ]
        fs_mutation_ops = sorted(
            f"{effect['provider']}.{effect['operation']}" for effect in fs_mutations
        )
        assert fs_mutation_ops == ["filesystem.delete_file", "filesystem.write_text"], summary
        assert all(
            effect["rollback_class"] == "irreversible"
            and effect["rollback_status"] == "not_supported"
            for effect in fs_mutations
        ), fs_mutations
        assert restore_result["restore_external_policy"] == "report_only"
        print(
            f"stage 9  PASS: paired restore — agentvfs rollback {rolled_to[:16]}... undid the FS; "
            f"libOS restore {libos_checkpoint_id} reverted object payload to v1 and released the ghost"
        )
        print(
            f"          libOS reported the FS mutations {fs_mutation_ops} as irreversible/not_supported "
            f"under restore_external_policy={restore_result['restore_external_policy']!r} "
            f"(summary={json.dumps(summary, sort_keys=True)})"
        )

        assert not (source / "plan.txt").exists()
        assert (source / "seed_b.txt").read_text(encoding="utf-8") == "bravo seed"
        print("stage 10 PASS: original --from source dir untouched (COW isolation)")
    finally:
        failures: list[str] = []
        if runtime is not None:
            try:
                close_runtime(runtime)
            except Exception as exc:  # noqa: BLE001 - teardown must not mask the real failure
                failures.append(f"runtime close: {exc}")
        if ws is not None:
            try:
                ws.stop()
                ws.remove()
            except Exception as exc:  # noqa: BLE001
                failures.append(f"workspace stop: {exc}")
        shutil.rmtree(source, ignore_errors=True)
        if failures:
            print(f"teardown  FAIL: {'; '.join(failures)}")
        else:
            print("teardown  PASS: runtime closed, workspace stopped and removed")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as exc:  # noqa: BLE001 - any failure exits non-zero
        print(f"FAIL: {type(exc).__name__}: {exc}")
        sys.exit(1)
