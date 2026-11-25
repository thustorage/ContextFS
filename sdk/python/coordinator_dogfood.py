#!/usr/bin/env python3
"""P145 custom-resolution and resumable-coordinator dogfood."""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
import tempfile
import time
import traceback
import unittest
from concurrent.futures import ThreadPoolExecutor

_SDK_ROOT = os.path.dirname(os.path.abspath(__file__))
if _SDK_ROOT not in sys.path:
    sys.path.insert(0, _SDK_ROOT)

from agentvfs import IntegrationCoordinator, Member, RepoClient  # noqa: E402
from dogfood import (  # noqa: E402
    Sidecar,
    read_host_file,
    read_json,
    repo_bin,
    stop_process,
    write_host_file,
    write_json,
)

READY_TIMEOUT_SECS = 120.0
CUSTOM_CONTENT = '{"owner":"main+agent-B","resolved":true}'


def run_agent(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(prog="coordinator_dogfood.py agent")
    parser.add_argument("--socket", required=True)
    parser.add_argument("--workspace", required=True)
    parser.add_argument("--root", required=True)
    parser.add_argument("--from", dest="from_head", required=True)
    parser.add_argument("--edit", dest="edits", action="append", default=[])
    parser.add_argument("--ready", required=True)
    parser.add_argument("--go", required=True)
    parser.add_argument("--out", required=True)
    parser.add_argument("--agent", required=True)
    parser.add_argument("--task", required=True)
    args = parser.parse_args(argv)
    try:
        client = RepoClient(args.socket, timeout=60.0)
        write_json(args.ready, {"head": args.from_head, "pid": os.getpid()})
        deadline = time.monotonic() + READY_TIMEOUT_SECS
        while not os.path.exists(args.go):
            if time.monotonic() > deadline:
                raise TimeoutError("coordinator never released the agent")
            time.sleep(0.02)
        with client.turn(
            args.workspace, agent=args.agent, task=args.task, turn=1
        ) as turn:
            with turn.tool_call("write-edits"):
                for edit in args.edits:
                    vpath, _, content = edit.partition("=")
                    write_host_file(args.root, vpath, content)
        write_json(args.out, {"head": turn.commit_id})
        return 0
    except Exception:
        traceback.print_exc()
        return 1


def run_resolver(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(prog="coordinator_dogfood.py resolver")
    parser.add_argument("--socket", required=True)
    parser.add_argument("--operation-id", required=True)
    parser.add_argument("--root", required=True)
    parser.add_argument("--ready", required=True)
    parser.add_argument("--go", required=True)
    args = parser.parse_args(argv)
    try:
        client = RepoClient(args.socket, timeout=60.0)
        coordinator = IntegrationCoordinator(client, "main", task="p145")
        report = client.fan_in_status(args.operation_id)
        tasks = coordinator.open_conflicts(report)
        if len(tasks) != 1:
            raise AssertionError(f"expected one conflict, got {tasks}")
        task = tasks[0]
        coordinator.resolution_workspace(task, "resolution-b", args.root)
        with client.turn(
            "resolution-b", agent="agent-b", task="p145-resolution", turn=2
        ) as turn:
            with turn.tool_call("merge-custom-content"):
                write_host_file(args.root, "/shared/plan.json", CUSTOM_CONTENT)
        for conflict in task.plan["conflicts"]:
            if conflict.get("resolution") is None:
                client.merge_resolve(
                    task.plan["id"],
                    path_hex=conflict["path_hex"],
                    resolution="workspace",
                    workspace="resolution-b",
                )
        write_json(
            args.ready,
            {"plan": task.plan["id"], "resolution_commit": turn.commit_id},
        )
        deadline = time.monotonic() + READY_TIMEOUT_SECS
        while not os.path.exists(args.go):
            if time.monotonic() > deadline:
                raise TimeoutError("test never released the resolver")
            time.sleep(0.02)
        coordinator.recover(args.operation_id)
        return 0
    except Exception:
        traceback.print_exc()
        return 1


def wait_json(
    path: str,
    process: subprocess.Popen,
    timeout: float = 120.0,
    log_path: str | None = None,
) -> dict:
    deadline = time.monotonic() + timeout
    while not os.path.exists(path):
        if process.poll() is not None:
            details = ""
            log_path = log_path or (
                process.stdout.name if process.stdout is not None else None
            )
            if log_path is not None:
                with open(log_path, "rb") as handle:
                    details = handle.read()[-4000:].decode("utf-8", "replace")
            raise AssertionError(
                f"child exited {process.returncode} before writing {path}:\n{details}"
            )
        if time.monotonic() > deadline:
            raise TimeoutError(f"child did not write {path}")
        time.sleep(0.02)
    return read_json(path)


@unittest.skipUnless(os.path.exists(repo_bin()), "agentvfs-repo binary is unavailable")
class CoordinatorDogfood(unittest.TestCase):
    def test_custom_resolution_and_two_process_recovery(self) -> None:
        tmp = tempfile.mkdtemp(prefix="agentvfs-p145-dogfood-")
        self.addCleanup(shutil.rmtree, tmp, True)
        sidecar = Sidecar(tmp, "p145-a")
        sidecar.start()
        self.addCleanup(sidecar.shutdown)
        client = RepoClient(sidecar.socket, timeout=60.0)
        client.require_capability("merge-resolve-entry-v1")
        coordinator = IntegrationCoordinator(client, "main", task="p145")

        host_main = os.path.join(tmp, "host-main")
        client.workspace_create("main", "main", root=host_main)
        with client.turn("main", agent="coordinator", task="p145", turn=0) as turn:
            with turn.tool_call("seed-base"):
                write_host_file(host_main, "/base.txt", "base-v0")
                write_host_file(host_main, "/shared/plan.json", '{"owner":"base"}')
        base_head = turn.commit_id

        specs = {
            "a": {
                "edits": ["/notes/a.md=plan from agent A", "/a-indep.txt=A"],
            },
            "b": {"edits": ['/shared/plan.json={"owner":"agent-B"}']},
            "c": {"edits": ["/notes/c.md=notes from agent C"]},
        }
        members = []
        for name, spec in specs.items():
            root = os.path.join(tmp, f"agent-{name}")
            member = coordinator.enroll(name, base_head, root=root)
            members.append(member)
            spec.update(
                member=member,
                root=root,
                ready=os.path.join(tmp, f"{name}-ready.json"),
                go=os.path.join(tmp, f"{name}-go"),
                out=os.path.join(tmp, f"{name}-out.json"),
            )

        for name, spec in specs.items():
            member: Member = spec["member"]
            log = open(os.path.join(tmp, f"agent-{name}.log"), "wb")
            spec["log"] = log
            self.addCleanup(log.close)
            spec["process"] = subprocess.Popen(
                [
                    sys.executable,
                    __file__,
                    "agent",
                    "--socket",
                    sidecar.socket,
                    "--workspace",
                    member.workspace,
                    "--root",
                    spec["root"],
                    "--from",
                    base_head,
                    "--ready",
                    spec["ready"],
                    "--go",
                    spec["go"],
                    "--out",
                    spec["out"],
                    "--agent",
                    f"agent-{name}",
                    "--task",
                    "p145-agent",
                ]
                + [arg for edit in spec["edits"] for arg in ("--edit", edit)],
                stdout=log,
                stderr=subprocess.STDOUT,
                env={**os.environ, "PYTHONPATH": _SDK_ROOT},
            )
            self.addCleanup(stop_process, spec["process"])
        for spec in specs.values():
            wait_json(spec["ready"], spec["process"])

        def release_agents() -> None:
            for spec in specs.values():
                open(spec["go"], "w").close()

        with ThreadPoolExecutor(max_workers=1) as pool:
            watches = pool.submit(
                coordinator.wait_heads,
                members,
                overall_timeout=120.0,
                on_watching=release_agents,
            )
            heads = watches.result(timeout=130)
        for name, spec in specs.items():
            self.assertEqual(spec["process"].wait(timeout=120), 0)
            output = wait_json(spec["out"], spec["process"])
            self.assertEqual(output["head"], heads[name])
            spec["head"] = heads[name]

        with client.turn("main", agent="coordinator", task="p145", turn=1) as turn:
            with turn.tool_call("advance-main"):
                write_host_file(host_main, "/shared/plan.json", '{"owner":"main"}')
                write_host_file(host_main, "/roadmap.md", "main roadmap")
        parent_head = turn.commit_id

        operation_id = f"p145-coordinator-{os.getpid()}"
        report = coordinator.integrate(operation_id, members, turn=2, tool_call="fan-in")
        self.assertEqual(report["status"], "CompletedWithIssues", report)
        for index, name in enumerate(("a", "b", "c")):
            self.assertEqual(report["steps"][index]["source_commit"], heads[name])
        merge_a = report["steps"][0]["status"]["Integrated"]["commit"]
        plan_b = report["steps"][1]["status"]["Conflicted"]["plan"]
        merge_c = report["steps"][2]["status"]["Integrated"]["commit"]
        self.assertNotEqual(merge_c, merge_a)

        client.checkpoint()
        sidecar.kill9()
        restarted = Sidecar(tmp, "p145-b")
        restarted.start()
        self.addCleanup(restarted.shutdown)
        client = RepoClient(restarted.socket, timeout=60.0)
        client.workspace_attach("main", branch="main")
        coordinator = IntegrationCoordinator(client, "main", task="p145")
        recovered = client.fan_in_status(operation_id)
        self.assertEqual(
            recovered["steps"][1]["status"]["Conflicted"]["plan"]["id"],
            plan_b["id"],
        )

        resolver_root = os.path.join(tmp, "resolution-b")
        resolver_ready = os.path.join(tmp, "resolver-ready.json")
        resolver_go = os.path.join(tmp, "resolver-go")
        resolver_log = open(os.path.join(tmp, "resolver.log"), "wb")
        self.addCleanup(resolver_log.close)
        resolver = subprocess.Popen(
            [
                sys.executable,
                __file__,
                "resolver",
                "--socket",
                restarted.socket,
                "--operation-id",
                operation_id,
                "--root",
                resolver_root,
                "--ready",
                resolver_ready,
                "--go",
                resolver_go,
            ],
            stdout=resolver_log,
            stderr=subprocess.STDOUT,
            env={**os.environ, "PYTHONPATH": _SDK_ROOT},
        )
        self.addCleanup(stop_process, resolver)
        resolution = wait_json(resolver_ready, resolver, log_path=resolver_log.name)
        resolver.kill()
        self.assertEqual(resolver.wait(timeout=30), -9)

        final = coordinator.resolve_conflicts(
            recovered,
            lambda task: self.fail("a ready plan must not be assigned again"),
        )
        self.assertEqual(final["status"], "Complete", final)
        merge_b = final["steps"][1]["status"]["Integrated"]["commit"]
        self.assertEqual(final["final_head"], merge_b)
        replay = client.fan_in(
            "main",
            operation_id,
            [member.branch for member in members],
            continue_on_conflict=True,
            agent="coordinator",
            task="p145",
            turn=2,
            tool_call="fan-in",
        )
        self.assertEqual(replay, final)

        provenance = client.show(resolution["resolution_commit"])["commit"]["commit"]
        self.assertEqual(provenance["agent_id"], "agent-b")
        self.assertEqual(provenance["task_id"], "p145-resolution")
        self.assertEqual(provenance["turn_id"], 2)
        self.assertEqual(provenance["tool_call_id"], "merge-custom-content")

        client.workspace_attach("main-host", root=host_main, allow_stale=True)
        client.refresh("main-host")
        self.assertEqual(read_host_file(host_main, "/shared/plan.json"), CUSTOM_CONTENT)
        self.assertNotEqual(CUSTOM_CONTENT, '{"owner":"main"}')
        self.assertNotEqual(CUSTOM_CONTENT, '{"owner":"agent-B"}')
        self.assertEqual(read_host_file(host_main, "/notes/a.md"), "plan from agent A")
        self.assertEqual(read_host_file(host_main, "/notes/c.md"), "notes from agent C")
        self.assertEqual(read_host_file(host_main, "/roadmap.md"), "main roadmap")

        commits = {entry["id"]: entry["commit"] for entry in client.log("main", limit=50)}
        self.assertEqual(commits[merge_b]["parents"], [merge_c, heads["b"]])
        self.assertEqual(commits[merge_c]["parents"], [merge_a, heads["c"]])
        self.assertEqual(commits[merge_a]["parents"], [parent_head, heads["a"]])
        client.checkpoint()
        client.gc()

        restarted.kill9()
        final_sidecar = Sidecar(tmp, "p145-c")
        final_sidecar.start()
        self.addCleanup(final_sidecar.shutdown)
        client = RepoClient(final_sidecar.socket, timeout=60.0)
        self.assertEqual(client.fan_in_status(operation_id), final)
        self.assertEqual(client.show(merge_b)["commit"]["id"], merge_b)
        verify_root = os.path.join(tmp, "verify-final")
        client.workspace_create(
            "verify-final", "verify/final", from_head=merge_b, root=verify_root
        )
        self.assertEqual(read_host_file(verify_root, "/shared/plan.json"), CUSTOM_CONTENT)
        self.assertEqual(read_host_file(verify_root, "/notes/a.md"), "plan from agent A")
        self.assertEqual(read_host_file(verify_root, "/notes/c.md"), "notes from agent C")


def main() -> int:
    if len(sys.argv) > 1 and sys.argv[1] == "agent":
        return run_agent(sys.argv[2:])
    if len(sys.argv) > 1 and sys.argv[1] == "resolver":
        return run_resolver(sys.argv[2:])
    unittest.main(argv=[sys.argv[0]] + sys.argv[1:])
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
