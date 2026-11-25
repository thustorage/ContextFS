#!/usr/bin/env python3
"""Gate39 adapter and real-authority tests; no model or Docker required."""
import json
import os
import shutil
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
sys.path.insert(0, str(HERE))

from collaboration_replay import (  # noqa: E402
    Authority,
    annotate_trajectory,
    apply_real_effect,
    attach_seeded_workspace,
    corpus_census,
    directory_manifest,
    pi_edit_operations,
    run_derived_collaboration,
    select_derived_effects,
)
from replay_driver import Driver  # noqa: E402
from session_trace_to_replay import merge  # noqa: E402
from test_converter import build_session  # noqa: E402
from test_trace_merge import build_trace  # noqa: E402


def annotation_test(tmp):
    tmp.mkdir(parents=True)
    instance = "test__instance-1"
    frozen = tmp / "frozen"
    generation = tmp / "generation" / instance / "sessions"
    frozen.mkdir()
    generation.mkdir(parents=True)
    session = build_session(tmp)
    shutil.copy2(session, generation / "session.jsonl")
    steps, _ = merge(str(session), build_trace(tmp), materialize_content=True)
    (frozen / f"{instance}.steps.jsonl").write_text(
        "".join(json.dumps(step) + "\n" for step in steps)
    )
    (frozen / f"{instance}.meta.json").write_text(json.dumps({
        "base_commit": "0" * 40,
        "image": "unused/test:image",
        "session_file": "session.jsonl",
        "replay_class": "clean",
    }))
    (frozen / "FREEZE.json").write_text(json.dumps({"instances": {
        instance: {"provider": "test-provider", "model": "test-model"}
    }}))
    annotated, info = annotate_trajectory(instance, frozen, tmp / "generation", tmp / "annotated")
    checkpoints = [step for step in annotated if step["kind"] == "verb"]
    assert len(checkpoints) == 5, checkpoints
    assert [step["turn"] for step in checkpoints] == [1, 3, 3, 4, 6]
    assert [step["tool_call"] for step in checkpoints] == ["c1", "c3", "c4", "c5", "c10"]
    assert [step["source_orig"] for step in checkpoints] == [4, 10, 12, 14, 16]
    captures = [step for step in annotated if step["kind"] == "capture"]
    assert [step["orig"] for step in captures] == [12, 14]
    generated = next(step for step in annotated if step.get("path") == "/testbed/generated.py")
    assert generated["source"] == "trace"
    assert generated["turn"] == 1 and generated["tool_call"] == "c1"
    assert info["session_id"] == "test-uuid" and info["live_llm_calls"] == 0


def derived_effects():
    return [
        {"kind": "edit", "path": "/testbed/src/main.py", "orig": 10,
         "edits": [{"oldText": "value = 'base'\n", "newText": "value = 'main'\n"}],
         "turn": 2, "tool_call": "main-call", "tool": "edit"},
        {"kind": "write", "path": "/testbed/tests/verify.py", "orig": 20,
         "content": "print('clean')\n", "turn": 3, "tool_call": "clean-call", "tool": "bash"},
        {"kind": "write", "path": "/testbed/tests/shared.py", "orig": 30,
         "content": "print('A')\n", "turn": 4, "tool_call": "a-call", "tool": "bash"},
        {"kind": "write", "path": "/testbed/tests/shared.py", "orig": 40,
         "content": "print('B')\n", "turn": 5, "tool_call": "b-call", "tool": "bash"},
    ]


def selection_test(tmp):
    effects = derived_effects()
    selected = select_derived_effects(effects)
    assert {role: step["orig"] for role, step in selected.items()} == {
        "main": 10, "c": 20, "a": 30, "b": 40,
    }
    root = tmp / "apply"
    (root / "src").mkdir(parents=True)
    (root / "src/main.py").write_text("value = 'base'\n")
    apply_real_effect(root, selected["main"])
    assert (root / "src/main.py").read_text() == "value = 'main'\n"
    apply_real_effect(root, selected["a"])
    assert (root / "tests/shared.py").read_text() == "print('A')\n"
    (root / ".agentvfs").mkdir()
    (root / ".agentvfs/workspace.json").write_text("not workload content")
    manifest = directory_manifest(root)
    assert manifest["src/main.py"][0] == "file" and len(manifest["src/main.py"]) == 3
    assert "tests/shared.py" in manifest and ".agentvfs/workspace.json" not in manifest
    try:
        apply_real_effect(root, dict(selected["a"], path="/testbed/../escape"))
    except ValueError:
        pass
    else:
        raise AssertionError("unsafe derived path was accepted")


def operation_capture_test(tmp):
    tmp.mkdir(parents=True)
    workspace = tmp / "workspace"
    workspace.mkdir()
    (workspace / "x.py").write_bytes(b"a = 1\nb = 2\n")
    run = tmp / "run"
    run.mkdir()
    rc = Driver.step_capture(
        __import__("types").SimpleNamespace(workspace=str(workspace), run_dir=run),
        {"path": "x.py", "orig": 42},
    )
    assert rc == 0
    assert (run / "edit-preimages/orig-42.bin").read_bytes() == b"a = 1\nb = 2\n"
    step = {
        "path": "/testbed/x.py",
        "edits": [{"oldText": "a = 1", "newText": "a = 2"}],
    }
    operations, capture = pi_edit_operations(
        b"a = 1\nb = 2\n", b"a = 2\nb = 2\n", step
    )
    assert capture == {"status": "captured", "operations": 1, "replacement_bytes": 5}
    assert operations[0]["start"] == 0 and operations[0]["end"] == 5
    assert bytes.fromhex(operations[0]["replacement_hex"]) == b"a = 2"
    _, fallback = pi_edit_operations(b"a = 1\n", b"a = 2\n", {
        "path": "/testbed/x.py",
        "edits": [{"oldText": "missing", "newText": "x"}],
    })
    assert fallback["status"] == "fallback"
    _, mismatch = pi_edit_operations(b"a = 1\nb = 2\n", b"wrong\n", step)
    assert mismatch["status"] == "fallback"


def census_test(tmp):
    tmp.mkdir(parents=True)
    instances = {
        "clean__episode-1": {"replay_class": "clean", "model": "test-model"},
        "high__episode-2": {"replay_class": "high", "model": "ignored-model"},
    }
    (tmp / "FREEZE.json").write_text(json.dumps({"instances": instances}))
    steps = derived_effects() + [{"kind": "exec", "command": "mv old new"}]
    (tmp / "clean__episode-1.steps.jsonl").write_text(
        "".join(json.dumps(step) + "\n" for step in steps)
    )
    (tmp / "high__episode-2.steps.jsonl").write_text('{"kind":"exec","command":"false"}\n')
    census = corpus_census(tmp)
    assert census["episodes"] == 1 and census["models"] == {"test-model": 1}
    assert census["steps"]["exec"] == 1
    assert census["steps"]["write"] == 3 and census["steps"]["edit"] == 1
    assert census["steps"]["exec_mv_token_candidates"] == 1
    assert census["steps"]["same_path_write_version_paths"] == 1
    assert census["steps"]["multi_session_effect_paths"] == 1
    assert census["derived_collaboration_candidates"] == 1


def authority_test(tmp):
    repo_bin = os.environ.get("AGENTVFS_REPO_BIN", str(REPO / "target/debug/agentvfs-repo"))
    if not Path(repo_bin).exists():
        print("test_collaboration_replay: authority test skipped (no agentvfs-repo)")
        return
    authority = Authority(tmp / "authority", repo_bin)
    client = None
    try:
        client = authority.start()
        seed = tmp / "seed"
        (seed / "src").mkdir(parents=True)
        (seed / "src/main.py").write_text("value = 'base'\n")
        attach_seeded_workspace(client, "seed", "seed/main", seed)
        base = client.commit(
            "seed", agent="test-bootstrap", task="test", turn=0, tool_call="seed"
        )["commit"]
        info = {"instance": "test__instance-1", "model": "test-model"}
        client, report = run_derived_collaboration(
            authority, client, info, derived_effects(), base, tmp
        )
        assert report["initial_status"] == "CompletedWithIssues"
        assert report["conflicts"] == 1
        assert report["automatic_integrated_sources"] == 2
        assert report["final_content_verified"] and report["ancestry_verified"]
        assert report["resolved_bytes"] == len("print('B')\n".encode())
        assert client.show(report["source_heads"]["a"])["commit"]["commit"]["turn_id"] == 4
    finally:
        authority.stop()


def clean_authority_test(tmp):
    repo_bin = os.environ.get("AGENTVFS_REPO_BIN", str(REPO / "target/debug/agentvfs-repo"))
    if not Path(repo_bin).exists():
        return
    authority = Authority(tmp / "authority", repo_bin)
    try:
        client = authority.start()
        seed = tmp / "seed"
        (seed / "src").mkdir(parents=True)
        (seed / "tests").mkdir()
        (seed / "src/main.py").write_text("value = 'base'\n")
        (seed / "tests/shared.py").write_text("first = 'base'\nsecond = 'base'\n")
        attach_seeded_workspace(client, "seed", "seed/main", seed)
        base = client.commit(
            "seed", agent="test-bootstrap", task="test", turn=0, tool_call="seed"
        )["commit"]
        effects = derived_effects()
        effects[2]["content"] = "first = 'A'\nsecond = 'base'\n"
        effects[3]["content"] = "first = 'base'\nsecond = 'B'\n"
        client, report = run_derived_collaboration(
            authority, client, {"instance": "test__clean-1", "model": "test-model"},
            effects, base, tmp,
        )
        assert report["initial_status"] == "Complete"
        assert report["conflicts"] == 0
        assert report["automatic_integrated_sources"] == 3
        assert report["resolver_interventions"] == 0
        assert report["resolved_bytes"] == 0
        assert report["final_head"] == report["merge_commits"]["c"]
        assert report["final_merge_content_oracle"] == "independent non-overlapping text three-way merge"
    finally:
        authority.stop()


def main():
    with tempfile.TemporaryDirectory(prefix="agentvfs-g39-test-") as directory:
        tmp = Path(directory)
        annotation_test(tmp / "annotation")
        selection_test(tmp / "selection")
        operation_capture_test(tmp / "operation-capture")
        census_test(tmp / "census")
    with tempfile.TemporaryDirectory(prefix="agentvfs-g39-authority-") as directory:
        authority_test(Path(directory))
    with tempfile.TemporaryDirectory(prefix="agentvfs-g39-clean-") as directory:
        clean_authority_test(Path(directory))
    print("test_collaboration_replay: all assertions passed")


if __name__ == "__main__":
    main()
