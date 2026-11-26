#!/usr/bin/env python3
"""Validate layered merge, agent resolution, and rebase on real recorded effects."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import py_compile
import sys
import time
from pathlib import Path
from types import SimpleNamespace

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(REPO / "sdk/python"))

from agentvfs import AgentResolutionLoop, ResolutionDecision  # noqa: E402
from collaboration_replay import (  # noqa: E402
    Authority,
    host_effect_path,
    run_gate39,
    write_json,
)


def read_effect(root, path):
    return host_effect_path(root, {"path": path})[1].read_bytes()


def compile_recorded_source(source_root, path, output, run_dir):
    source = host_effect_path(source_root, {"path": path})[1]
    output = Path(output)
    output.parent.mkdir(parents=True, exist_ok=True)
    py_compile.compile(
        str(source),
        cfile=str(output),
        dfile=path,
        doraise=True,
        invalidation_mode=py_compile.PycInvalidationMode.CHECKED_HASH,
    )
    return output.read_bytes()


def resolver_for(client, workspace, run_dir, name, allow_rebase=False):
    return AgentResolutionLoop(
        client,
        workspace,
        agent="gate45-resolver",
        task="layered-workload",
        allow_rebase=allow_rebase,
        report_path=str(run_dir / f"{name}-resolution.json"),
    )


def verify_commit(client, commit, parents):
    details = client.show(commit)["commit"]["commit"]
    if details["parents"] != parents:
        raise AssertionError(f"unexpected parents for {commit}: {details['parents']}")
    if details["edit_ops"]:
        raise AssertionError("rebased commits must not inherit stale edit operations")
    return details


def evaluate_text_merge(client, source, run_dir):
    workspace = "text-merge"
    root = run_dir / workspace
    client.workspace_create(workspace, "scenarios/text-merge", from_head=source["a"], root=str(root))
    plan = client.merge_plan(workspace, "agents/b/main")
    if plan["status"] != "open" or plan["conflicts"][0]["file_kind"] != "text":
        raise AssertionError("recorded A/B versions did not produce the expected text conflict")
    decision = ResolutionDecision.merge(
        "theirs", analysis="select the independently recorded B snapshot"
    )
    report = resolver_for(client, workspace, run_dir, workspace).resolve(
        plan["id"], lambda _: decision
    )
    merge = report["publication"]["commit"]
    verify_commit(client, merge, [source["a"], source["b"]])
    return {
        "status": report["status"],
        "head": merge,
        "parents": [source["a"], source["b"]],
        "file_kind": "text",
        "resolution": "theirs-recorded-b",
    }


def evaluate_text_rebase(client, source, run_dir):
    workspace = "text-rebase"
    root = run_dir / workspace
    client.workspace_create(workspace, "scenarios/text-rebase", from_head=source["a"], root=str(root))
    plan = client.merge_plan(workspace, "agents/b/main")

    def decide(current):
        if current["id"] == plan["id"]:
            return ResolutionDecision.rebase("linearize the recorded A change onto B")
        if current["conflicts"][0]["file_kind"] != "text":
            raise AssertionError("rebase changed the recorded conflict type")
        return ResolutionDecision.merge(
            "ours", analysis="select the already integrated recorded B snapshot"
        )

    report = resolver_for(client, workspace, run_dir, workspace, allow_rebase=True).resolve(
        plan["id"], decide
    )
    if report["status"] != "rebased":
        raise AssertionError(f"real rebase did not complete: {report}")
    head = report["completion"]["head"]
    verify_commit(client, head, [source["b"]])
    if client.show(source["a"])["commit"]["id"] != source["a"]:
        raise AssertionError("original pre-rebase head was lost")
    return {
        "status": report["status"],
        "head": head,
        "parents": [source["b"]],
        "original_head_retained": source["a"],
        "file_kind": "text",
        "resolution": "ours-recorded-b",
    }


def evaluate_binary_regeneration(client, info, selected, base, run_dir):
    path = selected["b"]["path"]
    if not path.endswith(".py"):
        raise AssertionError(f"binary regeneration needs a Python source, got {path}")
    generated = "generated/recorded-artifact.pyc"
    heads = {}
    for role in ("a", "b"):
        workspace = f"binary-{role}"
        root = run_dir / workspace
        client.workspace_create(workspace, f"scenarios/binary-{role}", from_head=base, root=str(root))
        output = host_effect_path(root, {"path": generated})[1]
        compile_recorded_source(run_dir / "derived" / role, path, output, run_dir)
        heads[role] = client.commit(
            workspace,
            agent=f"pi:{info['model']}",
            task=info["instance"],
            turn=selected[role]["turn"],
            tool_call=f"{selected[role]['tool_call']}-pyc",
        )["commit"]

    plan = client.merge_plan("binary-a", "scenarios/binary-b")
    if plan["status"] != "open" or plan["conflicts"][0]["file_kind"] != "binary":
        raise AssertionError("generated artifacts did not produce the expected binary conflict")
    expected = compile_recorded_source(
        run_dir / "derived" / "b", path, run_dir / "expected-b.pyc", run_dir
    )

    def decide(current):
        output = host_effect_path(run_dir / "binary-a", {"path": generated})[1]
        actual = compile_recorded_source(run_dir / "derived" / "b", path, output, run_dir)
        if actual != expected:
            raise AssertionError("deterministic regeneration is not reproducible")
        return ResolutionDecision.merge(
            "regenerate",
            workspace="binary-a",
            analysis="regenerate the artifact from the recorded B Python source",
            verify=lambda: read_effect(run_dir / "binary-a", generated) == expected,
        )

    report = resolver_for(client, "binary-a", run_dir, "binary-a").resolve(plan["id"], decide)
    merge = report["publication"]["commit"]
    verify_commit(client, merge, [heads["a"], heads["b"]])
    client.workspace_detach("binary-a")
    return {
        "status": report["status"],
        "head": merge,
        "parents": [heads["a"], heads["b"]],
        "file_kind": "binary",
        "resolution": "regenerate-recorded-b",
        "expected_sha256": hashlib.sha256(expected).hexdigest(),
        "compiler": sys.version,
        "generated_from_real_source": True,
        "source_path": path,
    }


def verify_fresh_content(client, run_dir, text_merge, text_rebase, binary, selected):
    checks = [
        (text_merge["head"], "verify-text-merge", selected["b"]["path"], selected["b"]["sha256_after_replay"]),
        (text_rebase["head"], "verify-text-rebase", selected["b"]["path"], selected["b"]["sha256_after_replay"]),
    ]
    for head, workspace, path, expected in checks:
        root = run_dir / workspace
        client.workspace_create(workspace, f"verify/{workspace}", from_head=head, root=str(root))
        actual = hashlib.sha256(read_effect(root, path)).hexdigest()
        if actual != expected:
            raise AssertionError(f"{workspace} content mismatch: {actual} != {expected}")
    root = run_dir / "verify-binary"
    client.workspace_create("verify-binary", "verify/binary", from_head=binary["head"], root=str(root))
    actual = hashlib.sha256(read_effect(root, "generated/recorded-artifact.pyc")).hexdigest()
    if actual != binary["expected_sha256"]:
        raise AssertionError("fresh binary regeneration content mismatch")
    return {
        "text_merge": True,
        "text_rebase": True,
        "binary_regeneration": True,
    }


def run(args):
    out_parent = Path(args.out_dir).resolve()
    out_parent.mkdir(parents=True, exist_ok=True)
    run_dir = out_parent / f"{args.instance}-{int(time.time())}-{os.getpid()}"
    run_dir.mkdir()
    replay_args = SimpleNamespace(
        instance=args.instance,
        frozen=str(Path(args.frozen).resolve()),
        generation=str(Path(args.generation).resolve()),
        out_dir=str(run_dir),
        repo_bin=args.repo_bin,
        skip_full_replay=True,
        census=False,
    )
    replay = run_gate39(replay_args)
    run_dir = Path(json.loads((run_dir / "latest-run.json").read_text())["run_dir"])
    collaboration = replay["collaboration"]
    source = collaboration["source_heads"]
    selected = collaboration["selected_effects"]
    authority = Authority(run_dir / "authority", args.repo_bin)
    try:
        client = authority.start()
        text_merge = evaluate_text_merge(client, source, run_dir)
        text_rebase = evaluate_text_rebase(client, source, run_dir)
        binary = evaluate_binary_regeneration(client, replay, selected, replay["base"], run_dir)
        client.checkpoint()
        client.gc()
        authority.kill9()
        client = authority.start()
        verified = verify_fresh_content(client, run_dir, text_merge, text_rebase, binary, selected)
        report = {
            "schema": "gate45-layered-workload-v1",
            "instance": args.instance,
            "model": replay["model"],
            "session_id": replay["session_id"],
            "natural_multi_agent_trace": False,
            "live_llm_calls": 0,
            "topology": "real single-agent effects with explicitly derived branches; no full trajectory replay in Gate45",
            "text_merge": text_merge,
            "text_rebase": text_rebase,
            "binary_regeneration": binary,
            "json_structured": {
                "supported": False,
                "reason": "the frozen clean corpus has no JSON path with either two distinct full-write versions or an independent Pi edit alternative chain",
            },
            "fresh_materialization_verified": verified,
            "recovery": "authority SIGKILL, restart, GC, fresh materialization",
        }
        write_json(run_dir / "gate45-report.json", report)
        write_json(out_parent / "latest-run.json", {"run_dir": str(run_dir), "report": str(run_dir / "gate45-report.json")})
        print(json.dumps({"gate45": "PASS", "report": report}, indent=2, sort_keys=True))
        return report
    finally:
        authority.stop()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--instance", default="django__django-14404")
    parser.add_argument("--frozen", default=str(HERE / "frozen500"))
    parser.add_argument("--generation", default=str(HERE / "out/qwen500-full-io"))
    parser.add_argument("--out-dir", default=str(REPO / "out/gate45-layered-workload"))
    parser.add_argument("--repo-bin", default=os.environ.get("AGENTVFS_REPO_BIN", str(REPO / "target/debug/agentvfs-repo")))
    args = parser.parse_args()
    run(args)


if __name__ == "__main__":
    main()
