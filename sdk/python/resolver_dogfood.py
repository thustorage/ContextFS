#!/usr/bin/env python3
"""Real-sidecar tests for the agent resolution decision loop."""

from __future__ import annotations

import os
import shutil
import sys
import tempfile
import unittest

_SDK_ROOT = os.path.dirname(os.path.abspath(__file__))
if _SDK_ROOT not in sys.path:
    sys.path.insert(0, _SDK_ROOT)

from agentvfs import AgentResolutionLoop, AgentVfsError, RepoClient, ResolutionDecision  # noqa: E402
from dogfood import Sidecar, host_path, repo_bin  # noqa: E402


def write_bytes(root: str, path: str, content: bytes) -> None:
    target = host_path(root, path)
    os.makedirs(os.path.dirname(target), exist_ok=True)
    with open(target, "wb") as handle:
        handle.write(content)


def read_bytes(root: str, path: str) -> bytes:
    with open(host_path(root, path), "rb") as handle:
        return handle.read()


@unittest.skipUnless(os.path.exists(repo_bin()), "agentvfs-repo binary is unavailable")
class ResolverDogfood(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.mkdtemp(prefix="agentvfs-resolver-")
        self.sidecar = Sidecar(self.tmp, "resolver")
        self.sidecar.start()
        self.addCleanup(self.sidecar.shutdown)
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.client = RepoClient(self.sidecar.socket, timeout=60.0)
        self.main_root = os.path.join(self.tmp, "main")
        self.feature_root = os.path.join(self.tmp, "feature")
        self.client.workspace_create("main", "main", root=self.main_root)

    def conflict(self, path: str, base: bytes, ours: bytes, theirs: bytes, expect_open: bool = True):
        write_bytes(self.main_root, path, base)
        base_head = self.client.commit("main", agent="base", task="resolver")["commit"]
        self.client.workspace_create("feature", "feature", from_head=base_head, root=self.feature_root)
        write_bytes(self.feature_root, path, theirs)
        feature_head = self.client.commit("feature", agent="feature", task="resolver")["commit"]
        write_bytes(self.main_root, path, ours)
        main_head = self.client.commit("main", agent="main", task="resolver")["commit"]
        plan = self.client.merge_plan("main", "feature")
        if expect_open:
            self.assertEqual(plan["status"], "open")
        return plan, main_head, feature_head

    def resolver(self, allow_rebase: bool = False) -> AgentResolutionLoop:
        return AgentResolutionLoop(
            self.client,
            "main",
            allow_rebase=allow_rebase,
            report_path=os.path.join(self.tmp, "resolution-report.json"),
        )

    def test_json_deterministic_merge_needs_no_agent_resolution(self) -> None:
        plan, _, _ = self.conflict(
            "/config.json",
            b'{"a":1,"b":2}',
            b'{"a":3,"b":2}',
            b'{"a":1,"b":4}',
            expect_open=False,
        )
        self.assertEqual(plan["status"], "ready")
        self.assertEqual(plan["conflicts"], [])
        report = self.resolver().resolve(plan["id"], lambda _: self.fail("callback must not run"))
        self.assertEqual(report["status"], "merged")
        self.client.refresh("main")
        with open(host_path(self.main_root, "/config.json"), "rb") as handle:
            import json
            self.assertEqual(json.load(handle), {"a": 3, "b": 4})

    def test_agent_custom_merge_and_verification(self) -> None:
        plan, _, _ = self.conflict("/shared.txt", b"base\n", b"main\n", b"feature\n")

        def resolve(current):
            self.assertEqual(current["conflicts"][0]["file_kind"], "text")
            write_bytes(self.main_root, "/shared.txt", b"combined\n")
            return ResolutionDecision.merge(
                "workspace",
                workspace="main",
                analysis="combine both edits",
                verify=lambda: read_bytes(self.main_root, "/shared.txt") == b"combined\n",
            )

        report = self.resolver().resolve(plan["id"], resolve)
        self.assertEqual(report["status"], "merged")
        self.assertEqual(report["file_kinds"], ["text"])
        self.client.refresh("main")
        self.assertEqual(read_bytes(self.main_root, "/shared.txt"), b"combined\n")
        parents = self.client.log("main", limit=1)[0]["commit"]["parents"]
        self.assertEqual(len(parents), 2)

    def test_binary_is_regenerated_not_semantically_merged(self) -> None:
        plan, _, _ = self.conflict("/image.bin", b"base\0", b"main\0", b"feature\0")

        def resolve(current):
            self.assertEqual(current["conflicts"][0]["file_kind"], "binary")
            self.assertIn("regenerate", current["conflicts"][0]["resolution_hints"])
            write_bytes(self.main_root, "/image.bin", b"regenerated\0")
            return ResolutionDecision.merge(
                "regenerate", workspace="main", analysis="regenerate binary artifact"
            )

        report = self.resolver().resolve(plan["id"], resolve)
        self.assertEqual(report["status"], "merged")
        self.client.refresh("main")
        self.assertEqual(read_bytes(self.main_root, "/image.bin"), b"regenerated\0")

    def test_agent_reports_conflict_without_moving_head(self) -> None:
        plan, original, _ = self.conflict("/shared.txt", b"base\n", b"main\n", b"feature\n")
        report = self.resolver().resolve(
            plan["id"], lambda _: ResolutionDecision.report("semantic conflict remains")
        )
        self.assertEqual(report["status"], "conflicted")
        self.assertTrue(report["head_unchanged"])
        self.assertEqual(self.client.log("main", limit=1)[0]["id"], original)
        self.assertEqual(self.client.merge_status(plan["id"])["status"], "open")

    def test_verification_failure_leaves_head_unchanged(self) -> None:
        plan, original, _ = self.conflict("/shared.txt", b"base\n", b"main\n", b"feature\n")
        decision = ResolutionDecision.merge(
            "workspace", workspace="main", analysis="failed verification", verify=lambda: False
        )
        report = self.resolver().resolve(plan["id"], lambda _: decision)
        self.assertEqual(report["status"], "verification_failed")
        self.assertEqual(self.client.log("main", limit=1)[0]["id"], original)
        self.assertEqual(self.client.merge_status(plan["id"])["status"], "ready")

    def test_rebase_requires_explicit_permission(self) -> None:
        plan, original, _ = self.conflict("/shared.txt", b"base\n", b"main\n", b"feature\n")
        with self.assertRaises(AgentVfsError) as error:
            self.resolver().resolve(plan["id"], lambda _: ResolutionDecision.rebase("not allowed"))
        self.assertEqual(error.exception.kind, "invalid_input")
        self.assertEqual(self.client.log("main", limit=1)[0]["id"], original)

    def test_agent_rebases_only_with_explicit_permission(self) -> None:
        plan, original, onto = self.conflict("/shared.txt", b"base\n", b"main\n", b"feature\n")

        def resolve(current):
            if current["id"] == plan["id"]:
                return ResolutionDecision.rebase("rebase owned main branch")
            write_bytes(self.main_root, "/shared.txt", b"rebased\n")
            return ResolutionDecision.merge(
                "workspace", workspace="main", analysis="resolve replayed commit"
            )

        report = self.resolver(allow_rebase=True).resolve(plan["id"], resolve)
        self.assertEqual(report["status"], "rebased")
        self.client.refresh("main")
        self.assertEqual(read_bytes(self.main_root, "/shared.txt"), b"rebased\n")
        log = self.client.log("main", limit=1)[0]
        self.assertEqual(log["commit"]["parents"], [onto])
        self.assertNotEqual(log["id"], original)
        self.assertEqual(self.client.show(original)["commit"]["id"], original)
        with self.assertRaises(AgentVfsError) as error:
            self.client.merge_status(plan["id"])
        self.assertEqual(error.exception.kind, "not_found")


if __name__ == "__main__":
    unittest.main()
