#!/usr/bin/env python3
"""p139 dogfood: three real SDK agent processes + one coordinator.

Everything here runs against a REAL ``agentvfs-repo`` sidecar process over
the real Unix-socket protocol, using only the ``agentvfs`` SDK in this
package (stdlib-only; no third-party dependencies, no LLM — the "agents"
are three independent Python OS processes doing SDK work, not model calls).

Scenario (coordinator = this test, agents = spawned ``dogfood.py agent``
subprocesses, each with its own host directory and branch):

1. Coordinator seeds ``main`` with a base commit (turn context auto-commit).
2. Agent A forks at base and edits independent paths; agent B edits the
   shared path (guaranteed conflict); agent C edits independent paths.
3. The coordinator parks a ``watch`` on each agent branch BEFORE telling the
   agents to commit (the authority must release its registry while parked,
   or the agents would starve until the watch timeout), then lets them run
   and checks each watch reports ``changed=true`` with the agent's head.
4. ``main`` advances too (including the shared path).
5. Coordinator fan-in with ``continue_on_conflict``: A integrates, B
   conflicts, C integrates (``CompletedWithIssues``). Same ``operation_id``
   replays the stored report idempotently.
6. ``kill -9`` the authority; restart on the same store with a fresh
   socket; ``fan_in_status`` recovers the durable report unchanged.
7. Committing B's pre-crash conflict plan fails closed (``would_block``:
   the target advanced while B was conflicted), so the coordinator builds a
   FRESH plan for B, resolves ``theirs``, and publishes it.
8. Refresh the stale main host directory and verify every file and the
   full two-parent parent DAG (and the structured commit provenance).

Run it with the binary env var:

    AGENTVFS_REPO_BIN=$PWD/target/debug/agentvfs-repo \
        python3 sdk/python/dogfood.py -v

or through unittest discovery, which picks it up via
``sdk/python/tests/test_dogfood.py`` (skipped unless the binary exists).

``NetworkDogfood`` below adds the p142 two-authority scenario: direct-HTTP
clone, exact-commit push, stale-push rejection, pull merge, and remote restart.
It uses the same SDK without introducing a second remote client protocol.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import socket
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

from agentvfs import AgentVfsError, RepoClient  # noqa: E402

_REPO_ROOT = os.path.dirname(os.path.dirname(_SDK_ROOT))
DEFAULT_REPO_BIN = os.path.join(_REPO_ROOT, "target", "debug", "agentvfs-repo")
REQUIRED_CAPABILITIES = (
    "fan-in",
    "remote-lifecycle",
    "watch-v1",
    "commit-metadata-v2",
)
WATCH_TIMEOUT_MS = 30000
READY_TIMEOUT_SECS = 120.0
REMOTE_TOKEN = "agentvfs-p142-sdk-token"


def repo_bin() -> str:
    return os.environ.get("AGENTVFS_REPO_BIN") or DEFAULT_REPO_BIN


def stop_process(process: subprocess.Popen) -> None:
    if process.poll() is None:
        process.kill()
    process.wait(timeout=30)


def write_json(path: str, payload: dict) -> None:
    temporary = f"{path}.tmp-{os.getpid()}"
    try:
        with open(temporary, "w", encoding="utf-8") as handle:
            json.dump(payload, handle)
        os.replace(temporary, path)
    finally:
        try:
            os.unlink(temporary)
        except FileNotFoundError:
            pass


def read_json(path: str) -> dict:
    with open(path, "r", encoding="utf-8") as handle:
        return json.load(handle)


def host_path(root: str, vpath: str) -> str:
    """Host-directory path for a vpath ("/a/b" -> root/a/b)."""
    if not vpath.startswith("/"):
        raise ValueError(f"vpaths carry a leading slash: {vpath}")
    parts = vpath[1:].split("/")
    if any(part in ("", ".", "..") for part in parts):
        raise ValueError(f"bad vpath {vpath}")
    return os.path.join(root, *parts)


def write_host_file(root: str, vpath: str, content: str) -> None:
    path = host_path(root, vpath)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as handle:
        handle.write(content)


def read_host_file(root: str, vpath: str) -> str:
    with open(host_path(root, vpath), "r", encoding="utf-8") as handle:
        return handle.read()


# ---------------------------------------------------------------------------
# the authority sidecar process
# ---------------------------------------------------------------------------


class Sidecar:
    """One resident ``agentvfs-repo serve`` process on its own store."""

    def __init__(self, directory: str, tag: str) -> None:
        self.directory = directory
        self.tag = tag
        self.store = os.path.join(directory, "store")
        self.socket = os.path.join(directory, f"repo-{tag}.sock")
        self.process: subprocess.Popen | None = None
        self.remote_url: str | None = None
        self.listen = False
        self._logs: list = []

    def start(self, listen=None) -> None:
        if listen is not None:
            self.listen = listen
        try:
            out = open(os.path.join(self.directory, f"serve-{self.tag}.out"), "wb")
            err = open(os.path.join(self.directory, f"serve-{self.tag}.err"), "wb")
            self._logs = [out, err]
            command = [repo_bin(), "serve", "--store", self.store, "--socket", self.socket]
            if self.listen:
                with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
                    probe.bind(("127.0.0.1", 0))
                    port = probe.getsockname()[1]
                command += ["--listen", f"127.0.0.1:{port}"]
                self.remote_url = f"http://127.0.0.1:{port}"
            env = dict(os.environ, AGENTVFS_REMOTE_TOKEN=REMOTE_TOKEN)
            self.process = subprocess.Popen(
                command,
                stdout=out,
                stderr=err,
                env=env,
            )
            deadline = time.monotonic() + 30.0
            last = "socket never appeared"
            while time.monotonic() < deadline:
                if self.process.poll() is not None:
                    err.flush()
                    raise RuntimeError(
                        f"sidecar exited early (code {self.process.returncode}): "
                        + self._tail_err()
                    )
                try:
                    with RepoClient(self.socket, timeout=2.0) as client:
                        client.ping()
                    return
                except AgentVfsError as error:
                    last = str(error)
                    time.sleep(0.05)
            raise RuntimeError(f"sidecar never answered ping: {last}")
        except BaseException:
            self.shutdown()
            raise

    def _tail_err(self) -> str:
        path = os.path.join(self.directory, f"serve-{self.tag}.err")
        try:
            with open(path, "rb") as handle:
                return handle.read()[-2000:].decode("utf-8", "replace")
        except OSError:
            return "<no stderr>"

    def kill9(self) -> None:
        if self.process is None or self.process.poll() is not None:
            raise RuntimeError("sidecar is not running")
        self.process.kill()  # SIGKILL: the literal kill -9 crash point
        self.process.wait(timeout=30)
        for handle in self._logs:
            handle.close()
        self._logs = []

    def shutdown(self) -> None:
        if self.process is None:
            for handle in self._logs:
                handle.close()
            self._logs = []
            return
        if self.process.poll() is None:
            try:
                with RepoClient(self.socket, timeout=5.0) as client:
                    client.shutdown()
                self.process.wait(timeout=15)
            except (AgentVfsError, subprocess.TimeoutExpired):
                self.process.kill()
                self.process.wait(timeout=15)
        for handle in self._logs:
            handle.close()
        self._logs = []


# ---------------------------------------------------------------------------
# agent role: one independent SDK agent process
# ---------------------------------------------------------------------------


def run_agent(argv: list[str]) -> int:
    """One agent process: fork at base, wait for GO, edit, auto-commit."""
    parser = argparse.ArgumentParser(prog="dogfood.py agent")
    parser.add_argument("--socket", required=True)
    parser.add_argument("--workspace", required=True)
    parser.add_argument("--branch", required=True)
    parser.add_argument("--from", dest="from_head", required=True)
    parser.add_argument("--root", required=True)
    parser.add_argument(
        "--edit",
        dest="edits",
        action="append",
        default=[],
        help="vpath=content, repeatable",
    )
    parser.add_argument("--ready", required=True)
    parser.add_argument("--go", required=True)
    parser.add_argument("--out", required=True)
    parser.add_argument("--agent", required=True)
    parser.add_argument("--task", required=True)
    parser.add_argument("--turn", type=int, required=True)
    args = parser.parse_args(argv)

    try:
        client = RepoClient(args.socket, timeout=60.0)
        client.ping()
        client.require_capability("commit-metadata-v2")
        info = client.workspace_create(
            args.workspace,
            args.branch,
            from_head=args.from_head,
            root=args.root,
        )
        write_json(
            args.ready,
            {
                "workspace": args.workspace,
                "branch": args.branch,
                "head": info["head"],
                "pid": os.getpid(),
            },
        )
        deadline = time.monotonic() + READY_TIMEOUT_SECS
        while not os.path.exists(args.go):
            if time.monotonic() > deadline:
                raise TimeoutError(f"coordinator never wrote {args.go}")
            time.sleep(0.02)

        # One turn = one auto-commit: the edits land with turn/tool_call
        # provenance without an explicit commit call.
        with client.turn(
            args.workspace, agent=args.agent, task=args.task, turn=args.turn
        ) as turn:
            with turn.tool_call("write-edits"):
                for edit in args.edits:
                    vpath, _, content = edit.partition("=")
                    write_host_file(args.root, vpath, content)

        write_json(
            args.out,
            {
                "workspace": args.workspace,
                "branch": args.branch,
                "head": turn.commit_id,
                "turn": args.turn,
            },
        )
        return 0
    except Exception:
        traceback.print_exc()
        return 1


# ---------------------------------------------------------------------------
# the coordinator: the dogfood test itself
# ---------------------------------------------------------------------------


@unittest.skipUnless(os.path.exists(repo_bin()), "agentvfs-repo binary is unavailable")
class ThreeAgentDogfood(unittest.TestCase):
    def test_fan_in_conflict_watch_and_crash_recovery(self) -> None:
        tmp = tempfile.mkdtemp(prefix="agentvfs-dogfood-")
        self.addCleanup(shutil.rmtree, tmp, True)
        sidecar = Sidecar(tmp, "a")
        sidecar.start()
        self.addCleanup(sidecar.shutdown)

        # --- capabilities -------------------------------------------------
        with RepoClient(sidecar.socket) as client:
            ping = client.ping()
        capabilities = frozenset(ping.get("capabilities", ()))
        missing = [cap for cap in REQUIRED_CAPABILITIES if cap not in capabilities]
        self.assertFalse(
            missing,
            f"sidecar {repo_bin()} lacks required capabilities {missing}; "
            "it must be built from a tree with watch-v1/fan-in/remote-lifecycle/"
            "commit-metadata-v2",
        )

        coordinator = RepoClient(sidecar.socket, timeout=60.0)

        # --- 1. base on main (auto-commit via the turn context) -----------
        host_main = os.path.join(tmp, "host-main")
        coordinator.workspace_create("main", "main", root=host_main)
        with coordinator.turn(
            "main", agent="coordinator", task="dogfood", turn=0
        ) as base_turn:
            with base_turn.tool_call("seed-base"):
                write_host_file(host_main, "/base.txt", "base-v0")
                write_host_file(host_main, "/shared/plan.json", '{"owner":"base"}')
        base_head = base_turn.commit_id
        self.assertRegex(base_head, r"^[0-9a-f]{64}$")

        # --- 2. three independent agent processes fork at base ------------
        agents = {
            "a": {
                "branch": "agents/a/dogfood",
                "edits": ["/notes/a.md=plan from agent A", "/a-indep.txt=A"],
            },
            "b": {
                "branch": "agents/b/dogfood",
                "edits": ["/shared/plan.json={\"owner\":\"agent-B\"}"],
            },
            "c": {
                "branch": "agents/c/dogfood",
                "edits": ["/notes/c.md=notes from agent C"],
            },
        }
        for name, spec in agents.items():
            spec.update(
                workspace=f"agent-{name}",
                root=os.path.join(tmp, f"host-{name}"),
                ready=os.path.join(tmp, f"ready-{name}.json"),
                go=os.path.join(tmp, f"go-{name}"),
                out=os.path.join(tmp, f"out-{name}.json"),
                agent=f"agent-{name}",
                task="dogfood",
                turn=1,
                log=open(os.path.join(tmp, f"agent-{name}.log"), "wb"),
            )
        self.addCleanup(lambda: [spec["log"].close() for spec in agents.values()])
        for name, spec in agents.items():
            spec["process"] = subprocess.Popen(
                [
                    sys.executable,
                    os.path.abspath(__file__),
                    "agent",
                    "--socket",
                    sidecar.socket,
                    "--workspace",
                    spec["workspace"],
                    "--branch",
                    spec["branch"],
                    "--from",
                    base_head,
                    "--root",
                    spec["root"],
                    "--agent",
                    spec["agent"],
                    "--task",
                    spec["task"],
                    "--turn",
                    str(spec["turn"]),
                    "--ready",
                    spec["ready"],
                    "--go",
                    spec["go"],
                    "--out",
                    spec["out"],
                    *(f"--edit={edit}" for edit in spec["edits"]),
                ],
                stdout=spec["log"],
                stderr=subprocess.STDOUT,
                env={
                    **os.environ,
                    "PYTHONPATH": os.pathsep.join(
                        [_SDK_ROOT, os.environ.get("PYTHONPATH", "")]
                    ).rstrip(os.pathsep),
                },
            )
            self.addCleanup(stop_process, spec["process"])

        for name, spec in agents.items():
            deadline = time.monotonic() + READY_TIMEOUT_SECS
            while not os.path.exists(spec["ready"]):
                if spec["process"].poll() is not None:
                    self.fail(f"agent {name} exited before ready; see {tmp}")
                if time.monotonic() > deadline:
                    self.fail(f"agent {name} never reported ready; see {tmp}")
                time.sleep(0.02)
            ready = read_json(spec["ready"])
            self.assertEqual(ready["head"], base_head, f"agent {name} fork head")

        # --- 3. park watches BEFORE the agents commit ----------------------
        # Each watch slot is a clean API workspace on the agent branch; the
        # parked watch must not block the agents' commits (the authority
        # releases the registry while waiting).
        for name, spec in agents.items():
            coordinator.workspace_attach(f"watch-{name}", branch=spec["branch"])

        def watch_branch(name: str) -> dict:
            watcher = RepoClient(sidecar.socket, timeout=5.0)
            return watcher.watch(
                f"watch-{name}", known_head=base_head, timeout_ms=WATCH_TIMEOUT_MS
            )

        with ThreadPoolExecutor(max_workers=3) as pool:
            watches = {name: pool.submit(watch_branch, name) for name in agents}
            for spec in agents.values():
                open(spec["go"], "w").close()
            watch_results = {
                name: future.result(timeout=90) for name, future in watches.items()
            }

        for name, spec in agents.items():
            try:
                returncode = spec["process"].wait(timeout=120)
            except subprocess.TimeoutExpired:
                spec["process"].kill()
                self.fail(f"agent {name} hung; see {tmp}")
            if returncode != 0:
                with open(spec["log"].name, "rb") as handle:
                    log_tail = handle.read()[-3000:].decode("utf-8", "replace")
                self.fail(f"agent {name} exited {returncode}:\n{log_tail}")
            out = read_json(spec["out"])
            self.assertRegex(out["head"], r"^[0-9a-f]{64}$")
            watch = watch_results[name]
            self.assertEqual(watch["workspace"], f"watch-{name}")
            self.assertEqual(watch["branch"], spec["branch"])
            self.assertTrue(
                watch["changed"],
                f"watch for {name} timed out instead of seeing the commit: {watch}",
            )
            self.assertEqual(watch["head"], out["head"], f"watch head for {name}")
            agents[name]["head"] = out["head"]

        head_a, head_b, head_c = agents["a"]["head"], agents["b"]["head"], agents["c"]["head"]

        # --- 4. main advances (shared path included) -----------------------
        with coordinator.turn(
            "main", agent="coordinator", task="dogfood", turn=1
        ) as advance_turn:
            with advance_turn.tool_call("advance-main"):
                write_host_file(host_main, "/shared/plan.json", '{"owner":"main"}')
                write_host_file(host_main, "/roadmap.md", "main roadmap")
        parent_head = advance_turn.commit_id

        # --- 5. fan-in with continue_on_conflict ---------------------------
        operation_id = f"dogfood-fanin-{os.getpid()}"
        report = coordinator.fan_in(
            "main",
            operation_id,
            sources=[agents["a"]["branch"], agents["b"]["branch"], agents["c"]["branch"]],
            continue_on_conflict=True,
            agent="coordinator",
            task="dogfood-fanin",
            turn=2,
            tool_call="fan-in",
        )
        self.assertEqual(report["status"], "CompletedWithIssues", report)
        self.assertEqual(report["operation_id"], operation_id)
        steps = report["steps"]
        self.assertEqual(
            [step["source"] for step in steps],
            [agents["a"]["branch"], agents["b"]["branch"], agents["c"]["branch"]],
        )
        merge_a = steps[0]["status"]["Integrated"]["commit"]
        plan_b = steps[1]["status"]["Conflicted"]["plan"]
        merge_c = steps[2]["status"]["Integrated"]["commit"]
        self.assertNotEqual(merge_a, head_a, "A integrates as a fresh merge commit")
        # The report embeds the raw durable MergePlan (serde enum variants),
        # not the merge-plan op's PlanDto: status "Open", byte-array paths.
        self.assertEqual(plan_b["status"], "Open")
        self.assertEqual(
            [bytes(conflict["path"]).decode() for conflict in plan_b["conflicts"]],
            ["/shared/plan.json"],
        )
        self.assertEqual(plan_b["conflicts"][0]["kind"], "BothModified", plan_b)
        self.assertEqual(report["final_head"], merge_c)
        self.assertEqual(coordinator.status("main")["head"], merge_c)
        # A's merge is a real two-parent merge commit.
        merge_a_parents = coordinator.show(merge_a)["commit"]["commit"]["parents"]
        self.assertEqual(sorted(merge_a_parents), sorted([parent_head, head_a]))

        # Same operation_id + identical request replays the durable report
        # instead of re-running (a different request under the same id
        # refuses with invalid_input).
        replay = coordinator.fan_in(
            "main",
            operation_id,
            sources=[agents["a"]["branch"], agents["b"]["branch"], agents["c"]["branch"]],
            continue_on_conflict=True,
            agent="coordinator",
            task="dogfood-fanin",
            turn=2,
            tool_call="fan-in",
        )
        self.assertEqual(replay["final_head"], merge_c)
        self.assertEqual(coordinator.fan_in_status(operation_id)["final_head"], merge_c)

        # --- 6. kill -9, restart on the same store -------------------------
        coordinator.checkpoint()
        sidecar.kill9()
        self.assertEqual(sidecar.process.returncode, -9, "sidecar must die by SIGKILL")
        restarted = Sidecar(tmp, "restart")
        restarted.start()
        self.addCleanup(restarted.shutdown)
        recovered_client = RepoClient(restarted.socket, timeout=60.0)

        recovered = recovered_client.fan_in_status(operation_id)
        self.assertEqual(recovered["final_head"], merge_c, "durable report survives")
        self.assertEqual(recovered["status"], "CompletedWithIssues")
        recovered_plan_b = recovered["steps"][1]["status"]["Conflicted"]["plan"]
        self.assertEqual(recovered_plan_b["id"], plan_b["id"])

        # --- 7. Replan B's stale plan, retaining its valid resolution -----
        # C advanced main past the plan's ours, so the old plan fails closed.
        resolved_old = recovered_client.merge_resolve(
            plan_b["id"], path="/shared/plan.json", resolution="theirs"
        )
        self.assertEqual(resolved_old["status"], "ready")
        with self.assertRaises(AgentVfsError) as stale:
            recovered_client.merge_commit(plan_b["id"])
        self.assertEqual(stale.exception.kind, "would_block", stale.exception.message)

        # Replanning needs no workspace slot after restart. C changed only
        # independent paths, so the complete conflict inputs are unchanged.
        replanned = recovered_client.merge_replan(plan_b["id"])
        self.assertEqual(replanned["status"], "ready")
        self.assertNotEqual(
            replanned["id"],
            plan_b["id"],
            "replanning creates a new durable object, not the stale one",
        )
        self.assertEqual(replanned["ours"], merge_c, "replan targets current main")
        self.assertEqual(replanned["conflicts"][0]["resolution"], "theirs")
        published = recovered_client.merge_commit(
            replanned["id"],
            agent="coordinator",
            task="resolve-b",
            turn=3,
            tool_call="merge-commit",
        )
        self.assertEqual(published["branch"], "main")
        merge_b = published["commit"]
        self.assertEqual(
            sorted(recovered_client.show(merge_b)["commit"]["commit"]["parents"]),
            sorted([merge_c, head_b]),
        )
        recovered_client.workspace_attach("main", branch="main")

        # --- 8. refresh the stale host directory; verify content + DAG -----
        # The host main directory is behind (host slots are never refreshed
        # implicitly), so the strict attach refuses; allow_stale + explicit
        # refresh is the documented restart path.
        recovered_client.workspace_attach("main-host", root=host_main, allow_stale=True)
        self.assertFalse(
            os.path.exists(host_path(host_main, "/notes/a.md")),
            "a host directory must not see fan-in content before refresh",
        )
        refreshed = recovered_client.refresh("main-host")
        self.assertEqual(refreshed["head"], merge_b)

        self.assertEqual(read_host_file(host_main, "/base.txt"), "base-v0")
        self.assertEqual(read_host_file(host_main, "/shared/plan.json"), '{"owner":"agent-B"}')
        self.assertEqual(read_host_file(host_main, "/notes/a.md"), "plan from agent A")
        self.assertEqual(read_host_file(host_main, "/a-indep.txt"), "A")
        self.assertEqual(read_host_file(host_main, "/notes/c.md"), "notes from agent C")
        self.assertEqual(read_host_file(host_main, "/roadmap.md"), "main roadmap")

        # Parent DAG: base -> forks -> parent -> merge_a -> merge_c -> merge_b.
        commits = {
            entry["id"]: entry["commit"]
            for entry in recovered_client.log("main", limit=50)
        }
        self.assertEqual(commits[merge_b]["parents"], [merge_c, head_b])
        self.assertEqual(commits[merge_c]["parents"], [merge_a, head_c])
        self.assertEqual(commits[merge_a]["parents"], [parent_head, head_a])
        self.assertEqual(commits[parent_head]["parents"], [base_head])
        self.assertEqual(commits[base_head]["parents"], [])
        for commit_id in (head_a, head_b, head_c):
            self.assertEqual(commits[commit_id]["parents"], [base_head])

        # Structured AVC2 fields and their AVC1-compatible encoding survive.
        self.assertEqual(commits[base_head]["agent_id"], "coordinator")
        self.assertEqual(commits[base_head]["session_id"], 0)
        self.assertEqual(commits[base_head]["turn_id"], 0)
        self.assertEqual(commits[base_head]["tool_call_id"], "seed-base")
        self.assertEqual(commits[base_head]["label"], "turn=0 tool_call=seed-base")
        self.assertEqual(commits[head_a]["agent_id"], "agent-a")
        self.assertEqual(commits[head_a]["session_id"], 1)
        self.assertEqual(commits[head_a]["turn_id"], 1)
        self.assertEqual(commits[head_a]["tool_call_id"], "write-edits")
        self.assertEqual(commits[head_a]["label"], "turn=1 tool_call=write-edits")
        self.assertEqual(commits[merge_b]["agent_id"], "coordinator")
        self.assertEqual(commits[merge_b]["session_id"], 3)
        self.assertEqual(commits[merge_b]["turn_id"], 3)
        self.assertEqual(commits[merge_b]["tool_call_id"], "merge-commit")

        # Workspaces survive inspection from a fresh client.
        self.assertEqual(recovered_client.status("main-host")["head"], merge_b)

        aborted = recovered_client.call("fan-in-abort", operation_id=operation_id)
        self.assertEqual(aborted["report"]["status"], "Aborted")
        forgotten = recovered_client.call("fan-in-forget", operation_id=operation_id)
        self.assertTrue(forgotten["forgotten"])
        recovered_client.checkpoint()
        recovered_client.gc()


@unittest.skipUnless(os.path.exists(repo_bin()), "agentvfs-repo binary is unavailable")
class EditOperationDogfood(unittest.TestCase):
    def test_avc3_operations_merge_binary_bytes_after_restart(self) -> None:
        tmp = tempfile.mkdtemp(prefix="agentvfs-edit-ops-dogfood-")
        self.addCleanup(shutil.rmtree, tmp, True)
        sidecar = Sidecar(tmp, "initial")
        sidecar.start()
        self.addCleanup(sidecar.shutdown)
        client = RepoClient(sidecar.socket, timeout=60.0)
        self.assertIn("edit-ops-v1", client.ping()["capabilities"])

        main_root = os.path.join(tmp, "main")
        client.workspace_create("main", "main", root=main_root)
        with client.turn("main", agent="coordinator", task="seed", turn=1):
            with open(host_path(main_root, "/f"), "wb") as stream:
                stream.write(b"abcdef\x00gh")
        base = client.status("main")["head"]

        roots = {}
        heads = {}
        for name in ("a", "b"):
            root = os.path.join(tmp, name)
            branch = f"agents/{name}/main"
            roots[name] = root
            client.workspace_create(name, branch, from_head=base, root=root)
        with client.turn("a", agent="agent-a", task="edit", turn=1) as turn:
            turn.replace_bytes(roots["a"], "/f", 1, 3, b"OO")
        heads["a"] = turn.commit_id
        with client.turn("b", agent="agent-b", task="edit", turn=1) as turn:
            turn.replace_bytes(roots["b"], "/f", 5, 6, b"T")
        heads["b"] = turn.commit_id

        plan = client.merge_plan("a", "agents/b/main")
        self.assertEqual(plan["status"], "ready", plan)
        client.checkpoint()
        sidecar.kill9()
        restarted = Sidecar(tmp, "restart")
        restarted.start()
        self.addCleanup(restarted.shutdown)
        recovered = RepoClient(restarted.socket, timeout=60.0)
        published = recovered.merge_commit(plan["id"])
        self.assertEqual(published["branch"], "agents/a/main")
        self.assertEqual(
            sorted(recovered.show(published["commit"])["commit"]["commit"]["parents"]),
            sorted([heads["a"], heads["b"]]),
        )

        recovered.workspace_attach("a-host", root=roots["a"], allow_stale=True)
        recovered.refresh("a-host")
        with open(host_path(roots["a"], "/f"), "rb") as stream:
            self.assertEqual(stream.read(), b"aOOdeT\x00gh")
        recovered.checkpoint()
        recovered.gc()


@unittest.skipUnless(os.path.exists(repo_bin()), "agentvfs-repo binary is unavailable")
class NetworkDogfood(unittest.TestCase):
    def test_clone_push_pull_and_remote_restart(self) -> None:
        tmp = tempfile.mkdtemp(prefix="agentvfs-network-dogfood-")
        self.addCleanup(shutil.rmtree, tmp, True)
        source_dir = os.path.join(tmp, "source")
        destination_dir = os.path.join(tmp, "destination")
        os.makedirs(source_dir)
        os.makedirs(destination_dir)
        source = Sidecar(source_dir, "source")
        destination = Sidecar(destination_dir, "destination")
        source.start(listen=True)
        destination.start()
        self.addCleanup(source.shutdown)
        self.addCleanup(destination.shutdown)
        source_client = RepoClient(source.socket, timeout=60.0)
        destination_client = RepoClient(destination.socket, timeout=60.0)
        for client in (source_client, destination_client):
            capabilities = client.ping()["capabilities"]
            self.assertIn("artifact-fetch-v1", capabilities)
            self.assertIn("remote-push-v1", capabilities)

        source_root = os.path.join(source_dir, "root")
        destination_root = os.path.join(destination_dir, "root")
        source_client.workspace_create("main", "main", root=source_root)
        with source_client.turn("main", agent="source", task="seed", turn=1) as turn:
            with turn.tool_call("write-base"):
                write_host_file(source_root, "/base.txt", "base")
        c1 = turn.commit_id

        cloned = destination_client.clone(source.remote_url, "main")
        self.assertEqual(cloned["commit"], c1)
        self.assertGreater(cloned["bytes_fetched"], 0)
        destination_client.workspace_create("main", "main", from_head=c1, root=destination_root)
        self.assertEqual(read_host_file(destination_root, "/base.txt"), "base")

        with destination_client.turn("main", agent="destination", task="edit", turn=1) as turn:
            with turn.tool_call("write-destination"):
                write_host_file(destination_root, "/destination.txt", "destination")
        c2 = turn.commit_id
        pushed = destination_client.push(
            source.remote_url,
            "main",
            "main",
            "sdk-c2",
            expected_old=c1,
        )
        self.assertEqual(pushed["commit"], c2)
        source_client.refresh("main")
        self.assertEqual(read_host_file(source_root, "/destination.txt"), "destination")

        with source_client.turn("main", agent="source", task="advance", turn=2) as turn:
            with turn.tool_call("write-source"):
                write_host_file(source_root, "/source.txt", "source")
        c3 = turn.commit_id
        with destination_client.turn("main", agent="destination", task="advance", turn=2) as turn:
            with turn.tool_call("write-divergent"):
                write_host_file(destination_root, "/divergent.txt", "divergent")
        c4 = turn.commit_id
        with self.assertRaises(AgentVfsError) as rejected:
            destination_client.push(
                source.remote_url,
                "main",
                "main",
                "sdk-c4-rejected",
                expected_old=c2,
            )
        self.assertEqual(rejected.exception.kind, "would_block")
        self.assertEqual(source_client.status("main")["head"], c3)

        pulled = destination_client.pull(
            "main",
            source.remote_url,
            "main",
            agent="destination",
            task="network-pull",
            turn=3,
            tool_call="pull",
        )
        self.assertTrue(pulled["merged"])
        merge = pulled["merge"]["commit"]
        self.assertEqual(
            destination_client.show(merge)["commit"]["commit"]["parents"],
            [c4, c3],
        )
        destination_client.refresh("main")
        self.assertEqual(read_host_file(destination_root, "/source.txt"), "source")
        self.assertEqual(read_host_file(destination_root, "/divergent.txt"), "divergent")

        source.kill9()
        source.start()
        recovered_source = RepoClient(source.socket, timeout=60.0)
        recovered_source.workspace_attach("main", root=source_root)
        fetched = destination_client.fetch_remote(source.remote_url, "main")
        self.assertEqual(fetched["commit"], c3)
        self.assertEqual(fetched["ranges_fetched"], 0)
        destination_client.checkpoint()
        destination_client.gc()
        recovered_source.checkpoint()
        recovered_source.gc()


def main(argv: list[str]) -> int:
    if argv[:1] == ["agent"]:
        return run_agent(argv[1:])
    unittest.main(verbosity=2)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
