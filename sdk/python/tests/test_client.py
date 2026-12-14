"""SDK unit tests against a fake authority: wire shapes, error kinds,
watch semantics, capability gating, and the turn/tool-call context."""

import json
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

from agentvfs import (  # noqa: E402
    AgentVfsError,
    CapabilityMissing,
    ProtocolError,
    RepoClient,
)
import fake_authority  # noqa: E402

HEX_A = "aa" * 32
HEX_B = "bb" * 32
HEX_C = "cc" * 32
FULL_CAPABILITIES = [
    "fan-in",
    "remote-lifecycle",
    "watch-v1",
    "commit-metadata-v2",
    "artifact-fetch-v1",
    "remote-push-v1",
    "merge-replan-v1",
    "merge-resolve-entry-v1",
    "edit-ops-v1",
    "workspace-session-v1",
    "merge-report-v1",
    "runtime-bundle-v1",
]


class ClientTestCase(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.authority = fake_authority.FakeAuthority(self.tmp.name)
        self.authority.start()
        self.client = RepoClient(self.authority.socket_path)
        self.addCleanup(self.authority.stop)
        self.addCleanup(self.client.close)

    def last_request(self):
        request = dict(self.authority.requests[-1])
        self.assertTrue(request.pop("keepalive"), "every client request must opt into keepalive")
        return request

    def last_line(self):
        request = json.loads(self.authority.raw_lines[-1])
        self.assertTrue(request.pop("keepalive"), "every client request must opt into keepalive")
        return json.dumps(request)


class PingCapabilityTest(ClientTestCase):
    def test_ping_wire_and_capability_cache(self):
        self.authority.result_for(
            "ping",
            {
                "pong": True,
                "service": "agentvfs-repo",
                "protocol": 1,
                "capabilities": FULL_CAPABILITIES,
            },
        )
        result = self.client.ping()
        self.assertTrue(result["pong"])
        self.assertEqual(self.last_request(), {"op": "ping"})
        self.assertEqual(frozenset(self.client.capabilities), frozenset(FULL_CAPABILITIES))
        # The capabilities cache is populated once; ping again refreshes it.
        self.authority.result_for("ping", {"pong": True, "capabilities": []})
        self.client.ping()
        self.assertEqual(frozenset(self.client.capabilities), frozenset())

    def test_require_capability_raises_when_missing(self):
        self.authority.result_for("ping", {"pong": True, "capabilities": ["fan-in"]})
        self.client.ping()
        with self.assertRaises(CapabilityMissing) as caught:
            self.client.require_capability("watch-v1")
        self.assertEqual(caught.exception.kind, "capability")
        self.assertEqual(caught.exception.capability, "watch-v1")
        with self.assertRaises(CapabilityMissing) as caught:
            self.client.merge_replan(HEX_A)
        self.assertEqual(caught.exception.capability, "merge-replan-v1")
        with self.assertRaises(CapabilityMissing) as caught:
            self.client.merge_resolve(
                HEX_A, path="/p", resolution="workspace", workspace="resolve"
            )
        self.assertEqual(caught.exception.capability, "merge-resolve-entry-v1")
        with self.assertRaises(CapabilityMissing) as caught:
            self.client.commit("ws", edit_ops=[{"path_hex": "2f66"}])
        self.assertEqual(caught.exception.capability, "edit-ops-v1")

    def test_capability_check_pings_lazily(self):
        self.authority.result_for("ping", {"pong": True, "capabilities": ["watch-v1"]})
        self.client.require_capability("watch-v1")
        self.assertEqual([request["op"] for request in self.authority.requests], ["ping"])


class WireShapeTest(ClientTestCase):
    def setUp(self):
        super().setUp()
        self.authority.result_for(
            "ping", {"pong": True, "capabilities": FULL_CAPABILITIES}
        )
        self.client.ping()

    def test_request_params_cross_verbatim(self):
        self.authority.result_for("workspace-create", {"id": "ws"})
        self.client.workspace_create(
            "ws", "agents/a", from_head=HEX_A, root="/tmp/root"
        )
        self.assertEqual(
            json.loads(self.last_line()),
            {
                "op": "workspace-create",
                "workspace": "ws",
                "branch": "agents/a",
                "from": HEX_A,
                "root": "/tmp/root",
            },
        )

    def test_none_params_are_omitted(self):
        self.authority.result_for("commit", {"commit": HEX_B})
        self.client.commit("ws")
        self.assertEqual(
            json.loads(self.last_line()), {"op": "commit", "workspace": "ws"}
        )

    def test_workspace_session_and_merge_report_wire_shapes(self):
        self.authority.result_for("workspace-prepare", {"prepared": HEX_B})
        self.client.workspace_prepare("ws", agent="a", turn=7)
        self.assertEqual(
            json.loads(self.last_line()),
            {
                "op": "workspace-prepare",
                "workspace": "ws",
                "agent": "a",
                "turn": 7,
            },
        )
        for method, op in (
            (self.client.workspace_publish, "workspace-publish"),
            (self.client.workspace_adopt, "workspace-adopt"),
            (self.client.workspace_recover, "workspace-recover"),
        ):
            self.authority.result_for(op, {"status": "completed"})
            method("ws")
            self.assertEqual(
                json.loads(self.last_line()), {"op": op, "workspace": "ws"}
            )
        self.authority.result_for("merge-report", {"plan": HEX_A, "entries": []})
        self.assertEqual(
            self.client.merge_report(HEX_A)["plan"], HEX_A
        )
        self.assertEqual(
            json.loads(self.last_line()), {"op": "merge-report", "plan": HEX_A}
        )

    def test_runtime_bundle_opt_in_crosses_without_changing_default(self):
        self.authority.result_for("fetch-remote", {"commit": HEX_B})
        self.client.fetch_remote("http://127.0.0.1:9999", "main", bundle=True)
        self.assertEqual(
            json.loads(self.last_line()),
            {
                "op": "fetch-remote",
                "url": "http://127.0.0.1:9999",
                "source_ref": "main",
                "remote_ref": "remotes/origin/main",
                "bundle": True,
            },
        )
        self.authority.result_for("push", {"commit": HEX_B})
        self.client.push("http://127.0.0.1:9999", "main", "main", "op-1", bundle=True)
        self.assertEqual(json.loads(self.last_line())["bundle"], True)

    def test_boolean_flags_cross_explicitly(self):
        self.authority.result_for("workspace-detach", {"detached": True})
        self.client.workspace_detach("ws", discard=True)
        self.assertEqual(
            json.loads(self.last_line()),
            {"op": "workspace-detach", "workspace": "ws", "discard": True},
        )
        self.authority.result_for("fan-in", {"report": {}})
        self.client.fan_in("ws", "op-1", ["b"])
        self.assertEqual(
            json.loads(self.last_line()),
            {
                "op": "fan-in",
                "workspace": "ws",
                "operation_id": "op-1",
                "sources": ["b"],
                "continue_on_conflict": False,
            },
        )

    def test_each_call_reuses_the_pooled_connection(self):
        self.authority.result_for("ping", {"pong": 1})
        self.authority.result_for("gc", {"gc": True})
        self.assertEqual(self.client.call("ping"), {"pong": 1})
        self.assertEqual(self.client.call("gc"), {"gc": True})
        self.assertEqual(self.authority.connections, 1)
        self.assertEqual(
            [request["op"] for request in self.authority.requests][-2:],
            ["ping", "gc"],
        )
        self.assertTrue(all(request["keepalive"] for request in self.authority.requests))

    def test_legacy_close_per_response_reconnects(self):
        self.authority.keepalive = False
        self.authority.result_for("ping", {"pong": 1})
        self.authority.result_for("gc", {"gc": True})
        self.assertEqual(self.client.call("ping"), {"pong": 1})
        self.assertEqual(self.client.call("gc"), {"gc": True})
        self.assertGreaterEqual(self.authority.connections, 2)

    def test_list_ops_unwrap_their_payload(self):
        self.authority.result_for("workspace-list", {"workspaces": [{"id": "ws"}]})
        self.assertEqual(self.client.workspace_list(), [{"id": "ws"}])
        self.authority.result_for("remote-list", {"refs": [{"remote_ref": "r"}]})
        self.assertEqual(self.client.remote_list(prefix="r/"), [{"remote_ref": "r"}])
        self.assertEqual(
            json.loads(self.last_line()),
            {"op": "remote-list", "prefix": "r/"},
        )

    def test_fan_in_and_status_unwrap_report(self):
        report = {"operation_id": "op-1", "status": "Complete"}
        self.authority.result_for("fan-in", {"report": report, "refreshed": []})
        self.assertEqual(self.client.fan_in("ws", "op-1", ["b"]), report)
        self.authority.result_for("fan-in-status", {"report": report})
        self.assertEqual(self.client.fan_in_status("op-1"), report)
        self.assertEqual(
            json.loads(self.last_line()),
            {"op": "fan-in-status", "operation_id": "op-1"},
        )
        self.authority.result_for("fan-in-continue", {"report": report})
        self.assertEqual(self.client.fan_in_continue("ws", "op-1"), report)
        self.assertEqual(
            json.loads(self.last_line()),
            {"op": "fan-in-continue", "workspace": "ws", "operation_id": "op-1"},
        )

    def test_merge_replan_wire_shape(self):
        self.authority.result_for("merge-replan", {"id": HEX_B, "status": "ready"})
        result = self.client.merge_replan(HEX_A)
        self.assertEqual(result["id"], HEX_B)
        self.assertEqual(
            json.loads(self.last_line()), {"op": "merge-replan", "plan": HEX_A}
        )

    def test_workspace_merge_resolution_wire_shape(self):
        self.authority.result_for("merge-resolve", {"id": HEX_A, "status": "ready"})
        result = self.client.merge_resolve(
            HEX_A,
            path="/shared.txt",
            resolution="workspace",
            workspace="resolve-b",
        )
        self.assertEqual(result["status"], "ready")
        self.assertEqual(
            json.loads(self.last_line()),
            {
                "op": "merge-resolve",
                "plan": HEX_A,
                "path": "/shared.txt",
                "resolution": "workspace",
                "workspace": "resolve-b",
            },
        )

    def test_workspace_merge_resolution_rejects_invalid_combinations(self):
        for kwargs in (
            {"path": "/p", "resolution": "workspace"},
            {"path": "/p", "resolution": "ours", "workspace": "resolve"},
        ):
            with self.subTest(kwargs=kwargs), self.assertRaises(AgentVfsError) as caught:
                self.client.merge_resolve(HEX_A, **kwargs)
            self.assertEqual(caught.exception.kind, "invalid_input")
        self.assertEqual(
            [request["op"] for request in self.authority.requests],
            ["ping"],
        )

    def test_oversized_request_fails_locally(self):
        with self.assertRaises(AgentVfsError) as caught:
            self.client.call("log", workspace="x" * (1 << 21))
        self.assertEqual(caught.exception.kind, "invalid_input")
        self.assertEqual(
            [request["op"] for request in self.authority.requests],
            ["ping"],
            "the oversized request never reaches the authority",
        )


class RemoteOperationTest(ClientTestCase):
    def setUp(self):
        super().setUp()
        self.authority.result_for(
            "ping", {"pong": True, "capabilities": FULL_CAPABILITIES}
        )
        self.client.ping()

    def test_clone_push_and_pull_wire_shapes(self):
        self.authority.result_for("fetch-remote", {"commit": HEX_A})
        cloned = self.client.clone(
            "http://repo.example",
            "main",
            expected_old=HEX_B,
            proxy="http://127.0.0.1:4001",
            min_run_bytes=4194304,
            scheduling_policy="always",
        )
        self.assertEqual(cloned["commit"], HEX_A)
        self.assertEqual(
            json.loads(self.last_line()),
            {
                "op": "fetch-remote",
                "url": "http://repo.example",
                "source_ref": "main",
                "remote_ref": "remotes/origin/main",
                "expected_old": HEX_B,
                "proxy": "http://127.0.0.1:4001",
                "min_run_bytes": 4194304,
                "scheduling_policy": "always",
            },
        )

        self.authority.result_for("push", {"commit": HEX_B})
        self.client.push(
            "http://repo.example", "main", "main", "push-1", expected_old=HEX_A
        )
        self.assertEqual(
            json.loads(self.last_line()),
            {
                "op": "push",
                "url": "http://repo.example",
                "source_ref": "main",
                "target_ref": "main",
                "expected_old": HEX_A,
                "operation_id": "push-1",
            },
        )

        self.authority.result_for("pull", {"merged": False, "plan": {"id": HEX_C}})
        pulled = self.client.pull(
            "ws",
            "http://repo.example",
            "main",
            agent="agent-a",
            task="task-1",
            turn=3,
            tool_call="pull",
        )
        self.assertFalse(pulled["merged"])
        self.assertEqual(
            json.loads(self.last_line()),
            {
                "op": "pull",
                "workspace": "ws",
                "url": "http://repo.example",
                "source_ref": "main",
                "remote_ref": "remotes/origin/main",
                "agent": "agent-a",
                "task": "task-1",
                "turn": 3,
                "tool_call": "pull",
            },
        )


class ErrorEnvelopeTest(ClientTestCase):
    def test_failure_envelope_raises_with_wire_kind(self):
        self.authority.error_for(
            "commit", "would_block", "agentvfs: fan-in requires a clean target"
        )
        with self.assertRaises(AgentVfsError) as caught:
            self.client.commit("ws")
        error = caught.exception
        self.assertEqual(error.kind, "would_block")
        self.assertIn("clean target", error.message)
        self.assertIn("would_block", str(error))

    def test_malformed_json_response_is_protocol_error(self):
        self.authority.raw_reply_for("ping", b"not json at all\n")
        with self.assertRaises(ProtocolError):
            self.client.ping()

    def test_success_without_result_is_protocol_error(self):
        self.authority.raw_reply_for("ping", b'{"ok": true}\n')
        with self.assertRaises(ProtocolError):
            self.client.ping()

    def test_failure_without_kind_is_protocol_error(self):
        self.authority.raw_reply_for("ping", b'{"ok": false, "error": {}}\n')
        with self.assertRaises(ProtocolError):
            self.client.ping()

    def test_two_line_response_is_protocol_error(self):
        self.authority.raw_reply_for("ping", b'{"ok": true}\n{"ok": true}\n')
        with self.assertRaises(ProtocolError):
            self.client.ping()

    def test_missing_socket_is_io_error(self):
        client = RepoClient(os.path.join(self.tmp.name, "absent.sock"))
        with self.assertRaises(AgentVfsError) as caught:
            client.ping()
        self.assertEqual(caught.exception.kind, "io")

    def test_slow_server_raises_client_timeout(self):
        gate = threading.Event()
        self.authority.handler_for(
            "ping", lambda request: gate.wait(10) or {"pong": True}
        )
        client = RepoClient(self.authority.socket_path, timeout=0.2)
        with self.assertRaises(AgentVfsError) as caught:
            client.ping()
        self.assertEqual(caught.exception.kind, "timeout")
        gate.set()


class WatchTest(ClientTestCase):
    def setUp(self):
        super().setUp()
        self.authority.result_for(
            "ping",
            {"pong": True, "capabilities": FULL_CAPABILITIES},
        )
        self.client.ping()

    def test_change_reported_with_wire_fields(self):
        self.authority.handler_for(
            "watch",
            lambda request: {
                "workspace": request["workspace"],
                "branch": "agents/a",
                "head": HEX_B,
                "changed": True,
            },
        )
        result = self.client.watch("ws-a", known_head=HEX_A, timeout_ms=1500)
        self.assertEqual(
            result,
            {"workspace": "ws-a", "branch": "agents/a", "head": HEX_B, "changed": True},
        )
        self.assertEqual(
            json.loads(self.last_line()),
            {
                "op": "watch",
                "workspace": "ws-a",
                "known_head": HEX_A,
                "timeout_ms": 1500,
            },
        )

    def test_unborn_watch_omits_known_head_and_default_timeout(self):
        self.authority.handler_for(
            "watch",
            lambda request: {
                "workspace": request["workspace"],
                "branch": "main",
                "head": HEX_A,
                "changed": True,
            },
        )
        result = self.client.watch("ws-main")
        self.assertTrue(result["changed"])
        self.assertEqual(json.loads(self.last_line()), {"op": "watch", "workspace": "ws-main"})

    def test_timeout_elapsed_reports_unchanged_head(self):
        self.authority.handler_for(
            "watch",
            lambda request: (
                time.sleep(0.3),
                {
                    "workspace": request["workspace"],
                    "branch": "agents/a",
                    "head": request.get("known_head"),
                    "changed": False,
                },
            )[-1],
        )
        result = self.client.watch("ws-a", known_head=HEX_A, timeout_ms=250)
        self.assertFalse(result["changed"])
        self.assertEqual(result["head"], HEX_A)

    def test_timeout_ms_is_clamped_to_wire_maximum(self):
        self.authority.handler_for(
            "watch",
            lambda request: {
                "workspace": request["workspace"],
                "branch": "b",
                "head": None,
                "changed": False,
            },
        )
        self.client.watch("ws", timeout_ms=999999)
        self.assertEqual(self.last_request()["timeout_ms"], 30000)

    def test_negative_timeout_ms_is_invalid_input(self):
        with self.assertRaises(AgentVfsError) as caught:
            self.client.watch("ws", timeout_ms=-1)
        self.assertEqual(caught.exception.kind, "invalid_input")

    def test_watch_without_capability_fails_closed(self):
        self.authority.result_for("ping", {"pong": True, "capabilities": ["fan-in"]})
        self.client.ping()
        with self.assertRaises(CapabilityMissing) as caught:
            self.client.watch("ws")
        self.assertEqual(caught.exception.capability, "watch-v1")
        self.assertEqual(
            [request["op"] for request in self.authority.requests],
            ["ping", "ping"],
            "no watch request is sent to an authority without the capability",
        )


class ProvenanceCapabilityTest(ClientTestCase):
    def setUp(self):
        super().setUp()
        self.authority.result_for(
            "ping", {"pong": True, "capabilities": ["fan-in"]}
        )
        self.client.ping()

    def test_commit_with_provenance_requires_commit_metadata(self):
        self.authority.result_for("commit", {"commit": HEX_B})
        with self.assertRaises(CapabilityMissing) as caught:
            self.client.commit("ws", agent="a", turn=1)
        self.assertEqual(caught.exception.capability, "commit-metadata-v2")
        self.authority.result_for(
            "ping", {"pong": True, "capabilities": FULL_CAPABILITIES}
        )
        self.client.ping()
        self.client.commit("ws", agent="a", task="t", turn=3, tool_call="edit")
        self.assertEqual(
            json.loads(self.last_line()),
            {
                "op": "commit",
                "workspace": "ws",
                "agent": "a",
                "task": "t",
                "turn": 3,
                "tool_call": "edit",
            },
        )

    def test_commit_without_provenance_skips_capability(self):
        self.authority.result_for("commit", {"commit": HEX_B})
        self.client.commit("ws")
        self.assertEqual(self.last_request()["op"], "commit")

    def test_agent_task_provenance_does_not_require_avc2(self):
        self.authority.result_for("commit", {"commit": HEX_B})
        self.client.commit("ws", agent="a", task="t", label="checkpoint")
        self.assertEqual(
            json.loads(self.last_line()),
            {
                "op": "commit",
                "workspace": "ws",
                "agent": "a",
                "task": "t",
                "label": "checkpoint",
            },
        )

    def test_turn_and_tool_call_fail_before_edits_without_avc2(self):
        with self.assertRaises(CapabilityMissing):
            self.client.turn("ws", turn=7)
        turn = self.client.turn("ws")
        with self.assertRaises(CapabilityMissing):
            with turn.tool_call("edit"):
                self.fail("tool_call body must not run without its capability")

    def test_remote_lifecycle_gating(self):
        self.authority.result_for("remote-prune", {"pruned": True})
        with self.assertRaises(CapabilityMissing):
            self.client.remote_prune("r/main", HEX_A)
        self.authority.result_for(
            "ping", {"pong": True, "capabilities": FULL_CAPABILITIES}
        )
        self.client.ping()
        self.assertTrue(self.client.remote_prune("r/main", HEX_A)["pruned"])
        self.assertEqual(
            json.loads(self.last_line()),
            {"op": "remote-prune", "remote_ref": "r/main", "expected_old": HEX_A},
        )


class TurnContextTest(ClientTestCase):
    def setUp(self):
        super().setUp()
        self.authority.result_for(
            "ping", {"pong": True, "capabilities": FULL_CAPABILITIES}
        )
        self.client.ping()
        commit = {"workspace": "ws", "branch": "b", "commit": HEX_B, "refreshed": []}
        self.authority.result_for("commit", commit)

    def test_turn_commits_on_clean_exit_with_tool_call_label(self):
        with self.client.turn("ws", agent="agent-a", task="t", turn=7) as turn:
            with turn.tool_call("write-edit"):
                pass
        self.assertEqual(turn.commit_id, HEX_B)
        self.assertEqual(turn.result["commit"], HEX_B)
        self.assertEqual(
            json.loads(self.last_line()),
            {
                "op": "commit",
                "workspace": "ws",
                "agent": "agent-a",
                "task": "t",
                "turn": 7,
                "tool_call": "write-edit",
            },
        )

    def test_last_tool_call_wins(self):
        with self.client.turn("ws") as turn:
            with turn.tool_call("first"):
                pass
            with turn.tool_call("second"):
                pass
        self.assertEqual(self.last_request()["tool_call"], "second")

    def test_turn_without_tool_call_commits_bare(self):
        with self.client.turn("ws", agent="a") as turn:
            pass
        self.assertEqual(
            json.loads(self.last_line()),
            {"op": "commit", "workspace": "ws", "agent": "a"},
        )
        self.assertEqual(turn.commit_id, HEX_B)

    def test_replace_bytes_records_original_ranges_and_adjusts_disk_offsets(self):
        root = self.tmp.name
        with open(os.path.join(root, "f"), "wb") as stream:
            stream.write(b"abcdefgh")
        with self.client.turn("ws") as turn:
            turn.replace_bytes(root, "/f", 1, 3, b"O")
            turn.replace_bytes(root, "/f", 5, 6, b"T")
        with open(os.path.join(root, "f"), "rb") as stream:
            self.assertEqual(stream.read(), b"aOdeTgh")
        self.assertEqual(
            self.last_request()["edit_ops"],
            [
                {"path_hex": "2f66", "start": 1, "end": 3, "replacement_hex": "4f"},
                {"path_hex": "2f66", "start": 5, "end": 6, "replacement_hex": "54"},
            ],
        )

    def test_replace_bytes_rejects_overlapping_original_ranges(self):
        root = self.tmp.name
        with open(os.path.join(root, "f"), "wb") as stream:
            stream.write(b"abcdefgh")
        with self.assertRaises(AgentVfsError) as caught:
            with self.client.turn("ws") as turn:
                turn.replace_bytes(root, "/f", 1, 3, b"O")
                turn.replace_bytes(root, "/f", 2, 4, b"X")
        self.assertEqual(caught.exception.kind, "invalid_input")
        with open(os.path.join(root, "f"), "rb") as stream:
            self.assertEqual(stream.read(), b"aOdefgh")

    def test_turn_body_error_commits_nothing(self):
        with self.assertRaises(RuntimeError):
            with self.client.turn("ws", agent="a"):
                raise RuntimeError("agent crashed mid-turn")
        self.assertEqual(
            [request["op"] for request in self.authority.requests], ["ping"]
        )

    def test_turn_commit_failure_propagates(self):
        self.authority.error_for("commit", "would_block", "stale")
        with self.assertRaises(AgentVfsError) as caught:
            with self.client.turn("ws"):
                pass
        self.assertEqual(caught.exception.kind, "would_block")


if __name__ == "__main__":
    unittest.main()
