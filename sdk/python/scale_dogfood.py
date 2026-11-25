#!/usr/bin/env python3
"""P146 workspace-scale measurements and correctness dogfood."""

from __future__ import annotations

import contextlib
import json
import math
import os
import shutil
import tempfile
import time
import unittest
from concurrent.futures import ThreadPoolExecutor

from dogfood import Sidecar, repo_bin, write_host_file
from agentvfs import AgentVfsError, RepoClient


def proc_metric(pid: int, name: str) -> int:
    with open(f"/proc/{pid}/status", encoding="utf-8") as handle:
        for line in handle:
            if line.startswith(f"{name}:"):
                value = line.split()[1]
                return int(value) * (1024 if name in ("VmRSS", "VmHWM") else 1)
    raise AssertionError(f"no {name} for pid {pid}")


def rss_bytes(pid: int) -> int:
    return proc_metric(pid, "VmRSS")


def percentile(values: list[float], fraction: float) -> float:
    ordered = sorted(values)
    return ordered[max(0, math.ceil(len(ordered) * fraction) - 1)]


def milliseconds(start: float) -> float:
    return (time.perf_counter() - start) * 1000.0


def continue_with_reresolution(client: RepoClient, operation_id: str, report: dict, path: str) -> dict:
    for _ in range(len(report["steps"]) + 1):
        report = client.fan_in_continue("main", operation_id)
        if report["status"] == "Complete":
            return report
        for step in report["steps"]:
            if "Conflicted" not in step["status"]:
                continue
            plan_id = step["status"]["Conflicted"]["plan"]["id"]
            plan = client.merge_status(plan_id)
            for conflict in plan["conflicts"]:
                if conflict.get("resolution") is None:
                    client.merge_resolve(plan_id, path=path, resolution="theirs")
    raise AssertionError(f"fan-in did not converge after re-resolution: {report}")


def measure_case(count: int, file_count: int) -> dict:
    tmp = tempfile.mkdtemp(prefix=f"agentvfs-p146-scale-{count}-")
    sidecar = Sidecar(tmp, "scale-a")
    try:
        sidecar.start()
        client = RepoClient(sidecar.socket, timeout=120.0)
        host_main = os.path.join(tmp, "main")
        client.workspace_create("main-host", "main", root=host_main)
        with client.turn("main-host", agent="scale", task="p146", turn=0) as turn:
            for index in range(file_count):
                write_host_file(
                    host_main,
                    f"/dir-{index % 16}/file-{index}.txt",
                    f"content-{index}-" + "x" * 96,
                )
        base = turn.commit_id
        with client.turn("main-host", agent="scale", task="p146", turn=1) as turn:
            write_host_file(host_main, "/next.txt", "next")
        target = turn.commit_id
        client.workspace_detach("main-host")
        rss_before = rss_bytes(sidecar.process.pid)

        create_latencies = []
        for index in range(count):
            started = time.perf_counter()
            client.workspace_create(
                f"agent-{index}", f"agents/{index}/main", from_head=base
            )
            create_latencies.append(milliseconds(started))
        rss_after_create = rss_bytes(sidecar.process.pid)

        client.workspace_attach("main", branch="main")

        def watch(index: int):
            watcher = RepoClient(sidecar.socket, timeout=120.0)
            return watcher.watch(f"agent-{index}", known_head=base, timeout_ms=30000)

        watch_started = time.perf_counter()
        with ThreadPoolExecutor(max_workers=count) as pool:
            futures = [pool.submit(watch, index) for index in range(count)]
            watch_ready_deadline = time.monotonic() + 10.0
            while proc_metric(sidecar.process.pid, "Threads") < count:
                if time.monotonic() > watch_ready_deadline:
                    raise AssertionError("watchers did not all park before reset")
                time.sleep(0.005)
            threads_during_watch = proc_metric(sidecar.process.pid, "Threads")
            for index in range(count):
                client.call("reset", workspace=f"agent-{index}", target=target)
            watch_results = [future.result(timeout=120) for future in futures]
        watch_ms = milliseconds(watch_started)
        assert all(result["changed"] for result in watch_results)
        assert all(result["head"] == target for result in watch_results)

        operation_id = f"scale-{count}-{os.getpid()}"
        fan_started = time.perf_counter()
        report = client.fan_in(
            "main",
            operation_id,
            [f"agents/{index}/main" for index in range(count)],
            continue_on_conflict=True,
            agent="scale",
            task="p146",
        )
        fan_in_ms = milliseconds(fan_started)
        assert report["status"] == "Complete", report
        assert len(report["steps"]) == count
        assert all("Integrated" in step["status"] for step in report["steps"])

        client.workspace_attach("main-writer", root=host_main)
        write_host_file(host_main, "/next.txt", "main-conflict")
        main_conflict = client.commit("main-writer", agent="scale", task="p146")["commit"]
        client.workspace_detach("main-writer")
        source_heads = []
        for index in range(2):
            root = os.path.join(tmp, f"conflict-agent-{index}")
            workspace = f"conflict-agent-{index}"
            client.workspace_create(
                workspace, f"agents/{index}/main", from_head=target, root=root
            )
            write_host_file(root, "/next.txt", f"agent-conflict-{index}")
            source_heads.append(
                client.commit(workspace, agent=f"agent-{index}", task="p146")["commit"]
            )
        conflict_operation_id = f"scale-conflict-{count}-{os.getpid()}"
        conflicted = client.fan_in(
            "main",
            conflict_operation_id,
            [f"agents/{index}/main" for index in range(count)],
            continue_on_conflict=True,
            agent="scale",
            task="p146",
        )
        assert conflicted["status"] == "CompletedWithIssues", conflicted
        conflict_steps = [
            step for step in conflicted["steps"] if "Conflicted" in step["status"]
        ]
        assert len(conflict_steps) == 2, conflicted
        for step in conflict_steps:
            plan = step["status"]["Conflicted"]["plan"]
            client.merge_resolve(
                plan["id"], path="/next.txt", resolution="theirs"
            )
        final = continue_with_reresolution(client, conflict_operation_id, conflicted, "/next.txt")
        assert final["status"] == "Complete", final
        assert len(final["steps"]) == count
        assert all("Integrated" in step["status"] for step in final["steps"])
        assert source_heads[0] != main_conflict

        client.checkpoint()
        gc_started = time.perf_counter()
        client.gc()
        gc_ms = milliseconds(gc_started)
        rss_before_restart = rss_bytes(sidecar.process.pid)
        sidecar.kill9()

        restarted = Sidecar(tmp, "scale-b")
        restarted.start()
        sidecar = restarted
        client = RepoClient(sidecar.socket, timeout=120.0)
        assert client.fan_in_status(operation_id) == report
        assert client.fan_in_status(conflict_operation_id) == final
        attach_latencies = []
        for index in range(count):
            started = time.perf_counter()
            client.workspace_attach(f"agent-{index}", branch=f"agents/{index}/main")
            attach_latencies.append(milliseconds(started))
        rss_after_attach = rss_bytes(sidecar.process.pid)
        client.gc()

        return {
            "workspaces": count,
            "base_files": file_count,
            "create_ms": {
                "p50": percentile(create_latencies, 0.50),
                "p95": percentile(create_latencies, 0.95),
                "max": max(create_latencies),
                "total": sum(create_latencies),
            },
            "attach_ms": {
                "p50": percentile(attach_latencies, 0.50),
                "p95": percentile(attach_latencies, 0.95),
                "max": max(attach_latencies),
                "total": sum(attach_latencies),
            },
            "watch_ms": watch_ms,
            "threads_during_watch": threads_during_watch,
            "hwm_bytes_after_attach": proc_metric(sidecar.process.pid, "VmHWM"),
            "fan_in_ms": fan_in_ms,
            "conflicted_sources": len(conflict_steps),
            "clean_report_bytes": len(json.dumps(report, separators=(",", ":"))),
            "final_report_bytes": len(json.dumps(final, separators=(",", ":"))),
            "gc_ms": gc_ms,
            "rss_bytes": {
                "before": rss_before,
                "after_create": rss_after_create,
                "before_restart": rss_before_restart,
                "after_attach": rss_after_attach,
                "create_delta": rss_after_create - rss_before,
                "attach_delta": rss_after_attach - rss_before_restart,
                "attach_delta_from_initial": rss_after_attach - rss_before,
            },
        }
    finally:
        sidecar.shutdown()
        shutil.rmtree(tmp, True)


def measure_harvest_fairness(file_count: int, file_bytes: int) -> dict:
    tmp = tempfile.mkdtemp(prefix="agentvfs-p146-harvest-")
    sidecar = Sidecar(tmp, "harvest")
    try:
        sidecar.start()
        client = RepoClient(sidecar.socket, timeout=120.0)
        root = os.path.join(tmp, "host")
        client.workspace_create("host", "main", root=root)
        payload = "x" * file_bytes
        for index in range(file_count):
            write_host_file(root, f"/large/file-{index}.bin", payload)
        started = time.perf_counter()
        ping_latencies = []
        with ThreadPoolExecutor(max_workers=1) as pool:
            harvest = pool.submit(client.status, "host", harvest=True)
            time.sleep(0.005)
            while not harvest.done():
                ping_started = time.perf_counter()
                client.ping()
                ping_latencies.append(milliseconds(ping_started))
            harvest.result(timeout=120)
        harvest_ms = milliseconds(started)
        if not ping_latencies:
            ping_started = time.perf_counter()
            client.ping()
            ping_latencies.append(milliseconds(ping_started))
        assert client.status("host")["tree"]["dirty"]
        client.workspace_detach("host")
        client.checkpoint()
        client.gc()
        return {
            "files": file_count,
            "file_bytes": file_bytes,
            "harvest_ms": harvest_ms,
            "ping_ms": max(ping_latencies),
            "ping_samples": len(ping_latencies),
            "ping_p50_ms": percentile(ping_latencies, 0.50),
            "ping_p95_ms": percentile(ping_latencies, 0.95),
            "ping_max_ms": max(ping_latencies),
        }
    finally:
        sidecar.shutdown()
        shutil.rmtree(tmp, True)


@contextlib.contextmanager
def authority_env(values: dict[str, str]):
    previous = {key: os.environ.get(key) for key in values}
    os.environ.update(values)
    try:
        yield
    finally:
        for key, value in previous.items():
            if value is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = value


def expect_kind(call, kind: str) -> str:
    try:
        call()
    except AgentVfsError as error:
        if error.kind != kind:
            raise AssertionError(f"expected {kind}, got {error.kind}: {error.message}") from error
        return error.message
    raise AssertionError(f"expected {kind}, operation succeeded")


def seed_host(client: RepoClient, root: str) -> str:
    client.workspace_create("main", "main", root=root)
    with client.turn("main", agent="scale", task="quota", turn=0) as turn:
        write_host_file(root, "/shared.txt", "base")
    return turn.commit_id


@unittest.skipUnless(os.path.exists(repo_bin()), "agentvfs-repo binary is unavailable")
class ScaleDogfood(unittest.TestCase):
    def test_workspace_scale(self):
        counts = [
            int(item)
            for item in os.environ.get("AGENTVFS_SCALE_COUNTS", "10,32,100").split(",")
        ]
        file_count = int(os.environ.get("AGENTVFS_SCALE_FILES", "256"))
        results = [measure_case(count, file_count) for count in counts]
        print(json.dumps({"workspace_scale": results}, sort_keys=True))
        self.assertEqual([item["workspaces"] for item in results], counts)
        if os.environ.get("AGENTVFS_SCALE_ENFORCE_BUDGET") == "1":
            for item in results:
                for metric in ("create_ms", "attach_ms"):
                    self.assertLessEqual(
                        item[metric]["p95"],
                        10.0,
                        f"{metric} p95 exceeded the frozen P146 budget: {item}",
                    )
                self.assertLessEqual(
                    item["create_ms"]["total"],
                    1000.0,
                    f"create total exceeded the frozen P146 budget: {item}",
                )

    def test_harvest_fairness(self):
        result = measure_harvest_fairness(
            int(os.environ.get("AGENTVFS_SCALE_HARVEST_FILES", "64")),
            int(os.environ.get("AGENTVFS_SCALE_HARVEST_BYTES", str(256 * 1024))),
        )
        print(json.dumps({"harvest_fairness": result}, sort_keys=True))
        self.assertGreater(result["harvest_ms"], 0)
        if os.environ.get("AGENTVFS_SCALE_ENFORCE_BUDGET") == "1":
            self.assertLessEqual(
                result["ping_max_ms"],
                15.0,
                f"harvest ping exceeded the frozen P146 budget: {result}",
            )

    def test_workspace_quota(self):
        with authority_env({"AGENTVFS_MAX_WORKSPACES": "2"}):
            tmp = tempfile.mkdtemp(prefix="agentvfs-p146-workspace-quota-")
            sidecar = Sidecar(tmp, "quota")
            try:
                sidecar.start()
                client = RepoClient(sidecar.socket, timeout=30.0)
                client.workspace_create("w1", "main")
                client.workspace_create("w2", "feature")
                expect_kind(
                    lambda: client.workspace_create("w3", "third"),
                    "would_block",
                )
                client.workspace_detach("w2")
                client.workspace_create("w3", "third")
            finally:
                sidecar.shutdown()
                shutil.rmtree(tmp, True)

    def test_watch_quota(self):
        with authority_env({"AGENTVFS_MAX_WATCHERS": "2"}):
            tmp = tempfile.mkdtemp(prefix="agentvfs-p146-watch-quota-")
            sidecar = Sidecar(tmp, "quota")
            try:
                sidecar.start()
                client = RepoClient(sidecar.socket, timeout=60.0)
                root = os.path.join(tmp, "main")
                base = seed_host(client, root)
                with client.turn("main", agent="scale", task="quota", turn=1) as turn:
                    write_host_file(root, "/next.txt", "next")
                target = turn.commit_id
                client.workspace_detach("main")
                for index in range(3):
                    client.workspace_create(
                        f"w{index}", f"agents/{index}/main", from_head=base
                    )
                with ThreadPoolExecutor(max_workers=2) as pool:
                    watches = [
                        pool.submit(
                            client.watch,
                            f"w{index}",
                            known_head=base,
                            timeout_ms=30000,
                        )
                        for index in range(2)
                    ]
                    deadline = time.monotonic() + 5.0
                    while True:
                        try:
                            message = expect_kind(
                                lambda: client.watch(
                                    "w2", known_head=base, timeout_ms=10
                                ),
                                "would_block",
                            )
                            self.assertIn("watch limit", message)
                            break
                        except AssertionError as error:
                            if "expected would_block" not in str(error):
                                raise
                            if time.monotonic() > deadline:
                                raise AssertionError(
                                    "watch quota did not engage while two watches were parked"
                                ) from error
                            time.sleep(0.01)
                    for index in range(3):
                        client.call("reset", workspace=f"w{index}", target=target)
                    results = [watch.result(timeout=30) for watch in watches]
                    self.assertTrue(all(result["changed"] for result in results))
                changed = client.watch("w2", known_head=base, timeout_ms=100)
                self.assertTrue(changed["changed"])
            finally:
                sidecar.shutdown()
                shutil.rmtree(tmp, True)

    def test_fan_in_quota(self):
        with authority_env({"AGENTVFS_FAN_IN_MAX_SOURCES": "2"}):
            tmp = tempfile.mkdtemp(prefix="agentvfs-p146-fan-in-quota-")
            sidecar = Sidecar(tmp, "quota")
            try:
                sidecar.start()
                client = RepoClient(sidecar.socket, timeout=60.0)
                root = os.path.join(tmp, "main")
                base = seed_host(client, root)
                for index in range(3):
                    client.workspace_create(
                        f"w{index}", f"agents/{index}/main", from_head=base
                    )
                expect_kind(
                    lambda: client.fan_in(
                        "main",
                        "over-limit",
                        [f"agents/{index}/main" for index in range(3)],
                    ),
                    "would_block",
                )
                expect_kind(
                    lambda: client.fan_in_status("over-limit"),
                    "not_found",
                )
                write_host_file(root, "/shared.txt", "main")
                client.commit("main", agent="scale", task="quota")
                source_root = os.path.join(tmp, "source")
                client.workspace_create(
                    "source", "agents/0/main", from_head=base, root=source_root
                )
                write_host_file(source_root, "/shared.txt", "source")
                client.commit("source", agent="scale", task="quota")
                conflicted = client.fan_in(
                    "main",
                    "within-limit",
                    ["agents/0/main", "agents/1/main"],
                    continue_on_conflict=True,
                )
                plan = conflicted["steps"][0]["status"]["Conflicted"]["plan"]
                client.merge_resolve(plan["id"], path="/shared.txt", resolution="theirs")
                final = client.fan_in_continue("main", "within-limit")
                self.assertEqual(final["status"], "Complete")
            finally:
                sidecar.shutdown()
                shutil.rmtree(tmp, True)

    def test_dirty_quota(self):
        with authority_env(
            {"AGENTVFS_MAX_DIRTY_ENTRIES": "2", "AGENTVFS_MAX_DIRTY_BYTES": "8"}
        ):
            tmp = tempfile.mkdtemp(prefix="agentvfs-p146-dirty-quota-")
            sidecar = Sidecar(tmp, "quota")
            try:
                sidecar.start()
                client = RepoClient(sidecar.socket, timeout=60.0)
                root = os.path.join(tmp, "main")
                client.workspace_create("main", "main", root=root)
                write_host_file(root, "/a.txt", "aaaa")
                write_host_file(root, "/b.txt", "bbbb")
                head = client.commit("main", agent="scale", task="quota")["commit"]
                write_host_file(root, "/c.txt", "c")
                write_host_file(root, "/d.txt", "d")
                write_host_file(root, "/e.txt", "e")
                expect_kind(
                    lambda: client.commit("main", agent="scale", task="quota"),
                    "would_block",
                )
                self.assertEqual(client.status("main")["tree"]["dirty"], [])
                for name in ("c.txt", "d.txt", "e.txt"):
                    os.remove(os.path.join(root, name))
                write_host_file(root, "/a.txt", "aaaaaaaaa")
                expect_kind(
                    lambda: client.commit("main", agent="scale", task="quota"),
                    "would_block",
                )
                self.assertEqual(client.status("main")["head"], head)
                client.refresh("main")
                write_host_file(root, "/a.txt", "aaaaaaaa")
                write_host_file(root, "/b.txt", "")
                final_head = client.commit("main", agent="scale", task="quota")["commit"]
                self.assertNotEqual(final_head, head)
            finally:
                sidecar.shutdown()
                shutil.rmtree(tmp, True)


if __name__ == "__main__":
    unittest.main()
