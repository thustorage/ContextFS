"""IntegrationCoordinator wire and recovery tests against a fake authority."""

import os
import sys
import tempfile
import unittest

_SDK = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
for path in (_SDK, os.path.dirname(os.path.abspath(__file__))):
    if path not in sys.path:
        sys.path.insert(0, path)

from agentvfs import (  # noqa: E402
    AgentVfsError,
    ConflictTask,
    IntegrationCoordinator,
    Member,
    RepoClient,
)
import fake_authority  # noqa: E402

HEX_A = "aa" * 32
HEX_B = "bb" * 32
HEX_C = "cc" * 32
CAPABILITIES = [
    "fan-in",
    "watch-v1",
    "merge-replan-v1",
    "merge-resolve-entry-v1",
]


class CoordinatorTestCase(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.authority = fake_authority.FakeAuthority(self.tmp.name)
        self.authority.start()
        self.addCleanup(self.authority.stop)
        self.authority.result_for(
            "ping", {"pong": True, "capabilities": CAPABILITIES}
        )
        self.coordinator = IntegrationCoordinator(
            RepoClient(self.authority.socket_path),
            "main",
        )
        self.addCleanup(self.coordinator.client.close)

    def requests(self, op):
        return [request for request in self.authority.requests if request["op"] == op]

    def conflict_report(self):
        return {
            "operation_id": "round-1",
            "status": "CompletedWithIssues",
            "steps": [
                {
                    "source": "agents/b/main",
                    "source_commit": HEX_B,
                    "status": {"Conflicted": {"plan": {"id": HEX_A}}},
                }
            ],
        }

    def complete_report(self):
        return {
            "operation_id": "round-1",
            "status": "Complete",
            "steps": [
                {
                    "source": "agents/b/main",
                    "source_commit": HEX_B,
                    "status": {
                        "Integrated": {"commit": HEX_C, "kind": "Merge"}
                    },
                }
            ],
        }

    def test_enroll_watch_and_integrate(self):
        self.authority.result_for("workspace-create", {"head": HEX_B})
        self.authority.result_for("workspace-list", {"workspaces": []})
        self.authority.result_for("workspace-attach", {"id": "watch"})
        self.authority.result_for("workspace-detach", {"detached": True})
        watch_calls = []

        def watch(request):
            watch_calls.append(request)
            changed = len(watch_calls) > 1
            return {
                "workspace": request["workspace"],
                "branch": "agents/a/main",
                "head": HEX_C if changed else HEX_B,
                "changed": changed,
            }

        self.authority.handler_for("watch", watch)
        report = self.complete_report()
        self.authority.result_for("fan-in", {"report": report})

        member = self.coordinator.enroll(
            "a", HEX_A, root="/tmp/a", branch="agents/a/main"
        )
        heads = self.coordinator.wait_heads([member], overall_timeout=5)
        integrated = self.coordinator.integrate("round-1", [member])

        self.assertEqual(heads, {"a": HEX_C})
        self.assertEqual(len(watch_calls), 2)
        self.assertEqual(watch_calls[0]["known_head"], HEX_B)
        self.assertEqual(watch_calls[1]["known_head"], HEX_B)
        self.assertEqual(integrated["status"], "Complete")
        self.assertEqual(self.requests("fan-in")[0]["sources"], ["agents/a/main"])
        self.assertEqual(len(self.requests("workspace-detach")), 1)

    def test_watch_setup_failure_detaches_new_slots(self):
        self.authority.result_for("workspace-list", {"workspaces": []})
        self.authority.result_for("workspace-attach", {"id": "watch"})
        self.authority.result_for("workspace-detach", {"detached": True})
        member = Member("a", "agent-a", "agents/a/main", HEX_A)

        def fail_release():
            raise RuntimeError("release failed")

        with self.assertRaisesRegex(RuntimeError, "release failed"):
            self.coordinator.wait_heads([member], on_watching=fail_release)
        self.assertEqual(len(self.requests("workspace-detach")), 1)
        self.assertEqual(self.requests("watch"), [])

    def test_custom_conflict_resolution_continues_to_complete(self):
        conflicted = self.conflict_report()
        complete = self.complete_report()
        continues = []

        def continue_fan_in(request):
            continues.append(request)
            return {"report": conflicted if len(continues) == 1 else complete}

        self.authority.handler_for("fan-in-continue", continue_fan_in)
        self.authority.result_for(
            "merge-status",
            {
                "id": HEX_A,
                "ours": HEX_C,
                "status": "open",
                "conflicts": [
                    {"path": "/p", "path_hex": "2f70", "resolution": None}
                ],
            },
        )
        self.authority.result_for("merge-resolve", {"id": HEX_A, "status": "ready"})
        resolved = []

        report = self.coordinator.resolve_conflicts(
            conflicted,
            lambda task: resolved.append(task) or "resolution-b",
        )

        self.assertEqual(report["status"], "Complete")
        self.assertEqual(len(resolved), 1)
        self.assertEqual(resolved[0].source_commit, HEX_B)
        self.assertEqual(len(continues), 2)
        resolve = self.requests("merge-resolve")[0]
        self.assertEqual(
            resolve,
            {
                "op": "merge-resolve",
                "plan": HEX_A,
                "path_hex": "2f70",
                "resolution": "workspace",
                "workspace": "resolution-b",
                "keepalive": True,
            },
        )

    def test_ready_plan_recovers_without_calling_resolver(self):
        conflicted = self.conflict_report()
        complete = self.complete_report()
        continues = []

        def continue_fan_in(request):
            continues.append(request)
            return {"report": conflicted if len(continues) == 1 else complete}

        self.authority.handler_for("fan-in-continue", continue_fan_in)
        self.authority.result_for(
            "merge-status",
            {
                "id": HEX_A,
                "ours": HEX_C,
                "status": "ready",
                "conflicts": [
                    {"path": "/p", "path_hex": "2f70", "resolution": "custom"}
                ],
            },
        )

        report = self.coordinator.resolve_conflicts(
            conflicted,
            lambda task: self.fail("a ready plan must not be assigned again"),
        )

        self.assertEqual(report["status"], "Complete")
        self.assertEqual(len(continues), 2)
        self.assertEqual(self.requests("merge-resolve"), [])

    def test_multi_step_changed_conflict_gets_a_new_resolution_round(self):
        first = {
            "operation_id": "round-1",
            "status": "CompletedWithIssues",
            "steps": [
                {
                    "source": "agents/a/main",
                    "source_commit": "a0" * 32,
                    "status": {"Conflicted": {"plan": {"id": HEX_A}}},
                },
                {
                    "source": "agents/b/main",
                    "source_commit": "b0" * 32,
                    "status": {"Conflicted": {"plan": {"id": HEX_B}}},
                },
            ],
        }
        changed = {
            "operation_id": "round-1",
            "status": "CompletedWithIssues",
            "steps": [
                {
                    "source": "agents/a/main",
                    "source_commit": "a0" * 32,
                    "status": {"Integrated": {"commit": HEX_C, "kind": "Merge"}},
                },
                {
                    "source": "agents/b/main",
                    "source_commit": "b0" * 32,
                    "status": {"Conflicted": {"plan": {"id": HEX_C}}},
                },
            ],
        }
        complete = {
            "operation_id": "round-1",
            "status": "Complete",
            "steps": [
                changed["steps"][0],
                {
                    "source": "agents/b/main",
                    "source_commit": "b0" * 32,
                    "status": {"Integrated": {"commit": HEX_A, "kind": "Merge"}},
                },
            ],
        }
        plans = {
            plan_id: {
                "id": plan_id,
                "ours": "d0" * 32,
                "status": "open",
                "conflicts": [
                    {
                        "path": f"/{suffix}",
                        "path_hex": f"2f{suffix}",
                        "resolution": None,
                    }
                ],
            }
            for plan_id, suffix in ((HEX_A, "61"), (HEX_B, "62"), (HEX_C, "63"))
        }
        self.authority.handler_for(
            "merge-status", lambda request: plans[request["plan"]]
        )
        self.authority.result_for("merge-resolve", {"status": "ready"})
        reports = [first, changed, complete]
        continues = []

        def continue_fan_in(request):
            continues.append(request)
            return {"report": reports[len(continues) - 1]}

        self.authority.handler_for("fan-in-continue", continue_fan_in)
        resolved = []
        report = self.coordinator.resolve_conflicts(
            first,
            lambda task: resolved.append(task.plan["id"])
            or f"resolution-{task.plan['id'][:2]}",
        )

        self.assertEqual(report["status"], "Complete")
        self.assertEqual(resolved, [HEX_A, HEX_B, HEX_C])
        self.assertEqual(len(continues), 3)
        self.assertEqual(
            [request["plan"] for request in self.requests("merge-resolve")],
            [HEX_A, HEX_B, HEX_C],
        )
        self.assertEqual(
            [request["workspace"] for request in self.requests("merge-resolve")],
            ["resolution-aa", "resolution-bb", "resolution-cc"],
        )

    def test_resolution_workspace_is_created_and_reattached(self):
        task = ConflictTask(
            "round-1",
            "agents/b/main",
            HEX_B,
            {"id": HEX_A, "ours": HEX_C, "status": "open", "conflicts": []},
        )
        root = os.path.join(self.tmp.name, "resolution")
        self.authority.result_for("workspace-list", {"workspaces": []})
        self.authority.result_for("workspace-create", {"head": HEX_C})
        self.authority.result_for("workspace-attach", {"id": "resolution-b"})

        self.coordinator.resolution_workspace(task, "resolution-b", root)
        create = self.requests("workspace-create")[0]
        self.assertEqual(create["from"], HEX_C)
        self.assertEqual(create["branch"], f"resolutions/{HEX_A}")

        metadata = os.path.join(root, ".agentvfs", "workspace.json")
        os.makedirs(os.path.dirname(metadata))
        with open(metadata, "w", encoding="utf-8") as handle:
            handle.write("{}")
        self.coordinator.resolution_workspace(task, "resolution-b", root)
        attach = self.requests("workspace-attach")[0]
        self.assertEqual(attach["root"], root)
        self.assertNotIn("branch", attach)

    def test_resolution_slot_validates_host_root(self):
        task = ConflictTask(
            "round-1",
            "agents/b/main",
            HEX_B,
            {"id": HEX_A, "ours": HEX_C, "status": "open", "conflicts": []},
        )
        for root in (None, os.path.join(self.tmp.name, "other")):
            self.authority.result_for(
                "workspace-list",
                {
                    "workspaces": [
                        {
                            "id": "resolution-b",
                            "branch": f"resolutions/{HEX_A}",
                            "root": root,
                        }
                    ]
                },
            )
            with self.subTest(root=root), self.assertRaises(AgentVfsError) as caught:
                self.coordinator.resolution_workspace(
                    task, "resolution-b", os.path.join(self.tmp.name, "resolution")
                )
            self.assertEqual(caught.exception.kind, "invalid_input")
        changed_task = ConflictTask(
            task.operation_id,
            task.source,
            task.source_commit,
            dict(task.plan, id=HEX_B),
        )
        self.authority.result_for(
            "workspace-list",
            {
                "workspaces": [
                    {
                        "id": "resolution-b",
                        "branch": f"resolutions/{HEX_A}",
                        "root": os.path.join(self.tmp.name, "resolution"),
                    }
                ]
            },
        )
        with self.assertRaises(AgentVfsError) as caught:
            self.coordinator.resolution_workspace(
                changed_task,
                "resolution-b",
                os.path.join(self.tmp.name, "resolution"),
            )
        self.assertEqual(caught.exception.kind, "invalid_input")
        self.assertEqual(self.requests("workspace-create"), [])
        self.assertEqual(self.requests("workspace-attach"), [])


if __name__ == "__main__":
    unittest.main()
