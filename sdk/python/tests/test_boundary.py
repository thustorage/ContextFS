"""Automatic commit-boundary tests against the scripted authority."""

import os
import sys
import tempfile
import threading
import time
import unittest

_SDK = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
for path in (_SDK, os.path.dirname(os.path.abspath(__file__))):
    if path not in sys.path:
        sys.path.insert(0, path)

from agentvfs import AgentVfsError, RepoClient  # noqa: E402
import fake_authority  # noqa: E402

HEX_A = "aa" * 32
HEX_B = "bb" * 32
HEX_C = "cc" * 32
CAPABILITIES = ["workspace-session-v1", "commit-metadata-v2", "edit-ops-v1"]


class BoundaryTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.authority = fake_authority.FakeAuthority(self.tmp.name)
        self.authority.start()
        self.addCleanup(self.authority.stop)
        self.authority.result_for(
            "ping", {"pong": True, "capabilities": CAPABILITIES}
        )
        self.client = RepoClient(self.authority.socket_path)
        self.addCleanup(self.client.close)
        self.client.ping()
        self.session_success(HEX_A, HEX_A)

    def session_success(self, intent, commit):
        self.authority.result_for(
            "workspace-prepare", {"id": intent, "prepared_commit": commit}
        )
        self.authority.result_for(
            "workspace-publish", {"status": "published", "commit": commit}
        )
        self.authority.result_for(
            "workspace-adopt",
            {
                "publication": {"status": "published", "commit": commit},
                "adopt": {"status": "adopted", "head": commit},
            },
        )

    def ops(self, op=None):
        if op is None:
            return [request["op"] for request in self.authority.requests]
        return [request for request in self.authority.requests if request["op"] == op]

    def test_turn_session_uses_prepare_publish_adopt(self):
        with self.client.turn(
            "ws", agent="agent-a", task="task-a", turn=7, boundary="session"
        ) as turn:
            with turn.tool_call("write-edit"):
                pass
        self.assertEqual(turn.commit_id, HEX_A)
        self.assertEqual(turn.result["adopt"]["status"], "adopted")
        self.assertEqual(
            self.ops(),
            ["ping", "workspace-prepare", "workspace-publish", "workspace-adopt"],
        )
        prepare = self.ops("workspace-prepare")[0]
        self.assertEqual(prepare["agent"], "agent-a")
        self.assertEqual(prepare["task"], "task-a")
        self.assertEqual(prepare["turn"], 7)
        self.assertEqual(prepare["tool_call"], "write-edit")
        self.assertEqual(self.ops("workspace-adopt")[0]["intent"], HEX_A)

    def test_legacy_turn_remains_the_default(self):
        self.authority.result_for("commit", {"commit": HEX_B})
        with self.client.turn("ws") as turn:
            pass
        self.assertEqual(turn.commit_id, HEX_B)
        self.assertEqual(self.ops(), ["ping", "commit"])

    def test_tool_call_is_an_explicit_session_boundary(self):
        with self.client.tool_call(
            "ws", "apply-patch", agent="agent-a", turn=9
        ) as turn:
            pass
        self.assertEqual(turn.commit_id, HEX_A)
        prepare = self.ops("workspace-prepare")[0]
        self.assertEqual(prepare["tool_call"], "apply-patch")
        self.assertEqual(prepare["turn"], 9)

    def test_session_cas_conflict_is_not_silently_retried_or_rebased(self):
        self.authority.result_for(
            "workspace-publish", {"status": "conflicted", "current": HEX_C}
        )
        with self.assertRaises(AgentVfsError) as caught:
            with self.client.turn("ws", boundary="session"):
                pass
        self.assertEqual(caught.exception.kind, "would_block")
        self.assertEqual(self.ops("workspace-adopt"), [])
        self.assertEqual(self.ops("commit"), [])

    def test_needs_recovery_reprepares_without_dropping_the_round(self):
        ids = [HEX_A, HEX_B]
        calls = []

        def prepare(request):
            index = min(len(calls), 1)
            calls.append(request)
            return {"id": ids[index], "prepared_commit": ids[index]}

        self.authority.handler_for("workspace-prepare", prepare)
        self.authority.handler_for(
            "workspace-publish",
            lambda request: {"status": "published", "commit": request["intent"]},
        )

        def adopt(request):
            status = "needs_recovery" if request["intent"] == HEX_A else "adopted"
            return {
                "publication": {"status": "published", "commit": request["intent"]},
                "adopt": {"status": status, "head": request["intent"], "reason": "drift"},
            }

        self.authority.handler_for("workspace-adopt", adopt)
        with self.client.turn("ws", boundary="session") as turn:
            pass
        self.assertEqual(turn.commit_id, HEX_B)
        self.assertEqual(len(calls), 2)
        self.assertEqual(len(self.ops("workspace-publish")), 2)
        self.assertEqual(len(self.ops("workspace-adopt")), 2)

    def test_quiesce_commits_after_idle_and_flush_commits_the_next_generation(self):
        prepared = threading.Event()
        calls = []

        def prepare(request):
            calls.append(request)
            prepared.set()
            commit = HEX_A if len(calls) == 1 else HEX_B
            return {"id": commit, "prepared_commit": commit}

        self.authority.handler_for("workspace-prepare", prepare)
        self.authority.handler_for(
            "workspace-publish",
            lambda request: {"status": "published", "commit": request["intent"]},
        )
        self.authority.handler_for(
            "workspace-adopt",
            lambda request: {
                "publication": {"status": "published", "commit": request["intent"]},
                "adopt": {"status": "adopted", "head": request["intent"]},
            },
        )
        with self.client.quiesce(
            "ws", idle_ms=20, agent="agent-a", turn=3
        ) as boundary:
            boundary.notify(tool_call="first", edit_ops=[{"path_hex": "2f66"}])
            self.assertTrue(prepared.wait(2.0), "idle worker did not prepare")
            deadline = time.monotonic() + 2.0
            while boundary.last_result is None and time.monotonic() < deadline:
                time.sleep(0.01)
            self.assertEqual(boundary.last_result["commit"], HEX_A)
            boundary.notify(tool_call="second")
            self.assertEqual(boundary.flush()["commit"], HEX_B)
        self.assertEqual(len(calls), 2)
        self.assertEqual([call["turn"] for call in calls], [3, 4])
        self.assertEqual([call["tool_call"] for call in calls], ["first", "second"])
        self.assertEqual(calls[0]["edit_ops"], [{"path_hex": "2f66"}])
        self.assertNotIn("edit_ops", calls[1])

    def test_quiesce_without_edits_or_after_body_error_commits_nothing(self):
        with self.client.quiesce("ws", idle_ms=10):
            pass
        with self.assertRaises(RuntimeError):
            with self.client.quiesce("ws", idle_ms=10_000) as boundary:
                boundary.notify()
                raise RuntimeError("body failed before the idle boundary")
        self.assertEqual(self.ops("workspace-prepare"), [])

    def test_quiesce_propagates_worker_failure(self):
        self.authority.result_for(
            "workspace-publish", {"status": "conflicted", "current": HEX_C}
        )
        with self.assertRaises(AgentVfsError) as caught:
            with self.client.quiesce("ws", idle_ms=10) as boundary:
                boundary.notify()
                boundary.flush()
        self.assertEqual(caught.exception.kind, "would_block")

    def test_invalid_idle_and_boundary_fail_before_edits(self):
        with self.assertRaises(AgentVfsError):
            self.client.quiesce("ws", idle_ms=0)
        with self.assertRaises(AgentVfsError):
            self.client.turn("ws", boundary="unknown")
        self.assertEqual(self.ops("workspace-prepare"), [])


if __name__ == "__main__":
    unittest.main()
