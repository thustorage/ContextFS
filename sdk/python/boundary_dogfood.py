#!/usr/bin/env python3
"""Real-authority automatic commit-boundary dogfood."""

import os
import sys
import tempfile
import time
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

from agentvfs import RepoClient
from dogfood import Sidecar, read_host_file, repo_bin, write_host_file


class DriftClient(RepoClient):
    def __init__(self, socket_path, root):
        super().__init__(socket_path, timeout=60.0)
        self.root = root
        self.injected = False

    def workspace_publish(self, workspace, intent=None):
        if not self.injected:
            self.injected = True
            write_host_file(self.root, "/drift.txt", "drift-preserved")
        return super().workspace_publish(workspace, intent=intent)


@unittest.skipUnless(os.path.exists(repo_bin()), "agentvfs-repo binary is unavailable")
class BoundaryDogfood(unittest.TestCase):
    def test_turn_tool_quiesce_drift_and_crash_recovery(self):
        with tempfile.TemporaryDirectory() as tmp:
            sidecar = Sidecar(tmp, "boundary")
            sidecar.start()
            client = RepoClient(sidecar.socket, timeout=60.0)
            root = os.path.join(tmp, "host")
            client.workspace_create("main", "main", root=root)

            with client.turn(
                "main", agent="boundary", task="p158", turn=1, boundary="session"
            ) as turn:
                with turn.tool_call("seed"):
                    write_host_file(root, "/one.txt", "one")
            c1 = turn.commit_id

            with client.tool_call(
                "main", "second", agent="boundary", task="p158", turn=2
            ) as turn:
                write_host_file(root, "/two.txt", "two")
            c2 = turn.commit_id

            with client.quiesce(
                "main", idle_ms=20, agent="boundary", task="p158", turn=3
            ) as boundary:
                write_host_file(root, "/three.txt", "three")
                boundary.notify(tool_call="third")
                deadline = time.monotonic() + 10.0
                while boundary.last_result is None and time.monotonic() < deadline:
                    time.sleep(0.01)
                self.assertIsNotNone(boundary.last_result, "idle commit did not finish")
                c3 = boundary.last_result["commit"]
                write_host_file(root, "/four.txt", "four")
                boundary.notify(tool_call="fourth")
                c4 = boundary.flush()["commit"]

            drifting = DriftClient(sidecar.socket, root)
            with drifting.turn(
                "main", agent="boundary", task="p158", turn=5, boundary="session"
            ) as turn:
                with turn.tool_call("race"):
                    write_host_file(root, "/race-base.txt", "race-base")
            c5 = turn.commit_id
            self.assertEqual(read_host_file(root, "/drift.txt"), "drift-preserved")

            write_host_file(root, "/recover.txt", "recover")
            prepared = client.workspace_prepare(
                "main", agent="boundary", task="p158", turn=6, tool_call="recover"
            )
            c6 = prepared["prepared_commit"]
            sidecar.kill9()
            restarted = Sidecar(tmp, "boundary-restart")
            restarted.start()
            try:
                recovered = RepoClient(restarted.socket, timeout=60.0)
                recovered.workspace_attach("main", root=root)
                report = recovered.workspace_recover("main")
                self.assertEqual(report["settled"][0]["status"], "completed")
                self.assertEqual(report["settled"][0]["head"], c6)
                self.assertEqual(recovered.status("main")["head"], c6)
                self.assertEqual(read_host_file(root, "/recover.txt"), "recover")

                c5_draft = recovered.show(c5)["commit"]["commit"]["parents"][0]
                expected_chain = [c6, c5, c5_draft, c4, c3, c2, c1]
                chain = []
                cursor = c6
                while cursor is not None:
                    chain.append(cursor)
                    shown = recovered.show(cursor)["commit"]
                    parents = shown["commit"]["parents"]
                    self.assertLessEqual(len(parents), 1)
                    cursor = parents[0] if parents else None
                self.assertEqual(chain, expected_chain)
                self.assertEqual(
                    [recovered.show(commit)["commit"]["commit"]["turn_id"] for commit in chain],
                    [6, 5, 5, 4, 3, 2, 1],
                )
                paths = {
                    entry["path"]
                    for commit in (c5, c6)
                    for entry in recovered.show(commit)["entries"]
                }
                self.assertIn("/race-base.txt", paths)
                self.assertIn("/drift.txt", paths)
                recovered.checkpoint()
                recovered.gc()
                recovered.shutdown()
                restarted.process.wait(timeout=15)
            finally:
                restarted.shutdown()

            print(
                "BOUNDARY_DOGFOOD_PASS "
                f"turn=1..6 quiesce=2 drift=preserved crash_recovered={c6}"
            )


if __name__ == "__main__":
    unittest.main(verbosity=2)
