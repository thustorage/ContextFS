#!/usr/bin/env python3
import csv
import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import harness
from adapters_fc import FcAgentvfsAdapter
from adapters_runtime import RuntimeFcAdapter


class RuntimeAdapterContractTest(unittest.TestCase):
    def test_no_legacy_lifecycle_or_watcher_hooks(self):
        self.assertFalse(issubclass(RuntimeFcAdapter, FcAgentvfsAdapter))
        self.assertTrue(RuntimeFcAdapter.runtime_drives_guest)
        for hook in ("at_verb", "verb_events", "respond", "post_verb",
                     "_runtime_checkpoint", "_runtime_restore", "_runtime_fork",
                     "_write_go"):
            self.assertFalse(hasattr(RuntimeFcAdapter, hook), hook)

    def test_typed_fs_only_config_is_built_at_compat_edge(self):
        env = {
            "AGENTVFS_RUNTIME_CAPTURE": "fs_only",
            "AGENTVFS_RUNTIME_SANDBOX_BIN": "/mnt/disk/bin/agentvfs-sandbox",
            "AGENTVFS_RUNTIME_FC_FIXTURE": "/mnt/disk/fixture",
            "AGENTVFS_FC_PREFAULT": "0",
        }
        with mock.patch.dict(os.environ, env, clear=True), \
                mock.patch.object(Path, "exists", return_value=True):
            adapter = RuntimeFcAdapter({
                "instance": "i", "shape": "reset",
                "run_dir": Path("/mnt/disk/runtime-adapter-test"),
            })
            config = adapter._config()
        self.assertEqual(config["mem"], {"capture": "fs_only"})
        self.assertIn("asfsdrain=1", config["firecracker"]["boot_args"])
        self.assertIn("asprefault=0", config["firecracker"]["boot_args"])

    def test_prepare_records_caller_and_runtime_timings(self):
        with tempfile.TemporaryDirectory() as tmp:
            adapter = object.__new__(RuntimeFcAdapter)
            adapter.run_dir = Path(tmp)
            adapter.cell = Path(tmp) / "cell"
            adapter.sandbox = adapter.cell / "sb"
            adapter._sdir = adapter.cell / "s"
            adapter._state_dir = adapter.cell / "state"
            adapter._cache = adapter.cell / "cache"
            adapter._store = adapter.cell / "store"
            adapter.compat = {"capture": "fs_only"}
            adapter._created = False
            adapter._op_seq = 0
            adapter._runtime_requests = []
            adapter._store_path = mock.Mock(return_value=adapter._store)
            adapter._config = mock.Mock(return_value={})
            adapter._start_server = mock.Mock()
            create = {"status": "ok", "receipt": {
                "state": "preparing", "timings": {"total_us": 6},
            }}
            start = {"status": "ok", "receipt": {
                "state": "running", "timings": {"total_us": 70},
            }}
            adapter._request = mock.Mock(side_effect=[({}, create), ({}, start)])
            adapter.prepare()
            evidence = json.loads(
                (adapter.run_dir / "run" / "runtime-prepare.json").read_text())
        self.assertEqual(evidence["timings"]["create"]["total_us"], 6)
        self.assertEqual(evidence["timings"]["start"]["total_us"], 70)
        self.assertIn("runtime_server_us", evidence["timings"])
        self.assertIn("create_caller_us", evidence["timings"])
        self.assertIn("start_caller_us", evidence["timings"])

    def test_receipt_metrics_do_not_own_checkpoint_state(self):
        adapter = object.__new__(RuntimeFcAdapter)
        adapter.compat = {"capture": "live_deferred"}
        adapter._metric_checkpoints = {}
        adapter._metric_checkpoint_labels = set()
        commit, tree, manifest = "1" * 64, "2" * 64, "3" * 64
        event = {
            "seq": 1, "verb": "checkpoint", "request": {"label": "c1", "pc": 4},
            "latency_us": 10, "responded": True, "store_bytes_delta": 0,
            "receipt": {
                "kind": "checkpoint", "commit": commit, "tree_root": tree,
                "manifest": manifest, "manifest_depth": 0,
                "runtime_snapshot_ref": manifest,
                "runtime_compat": {"vmm": "firecracker"},
                "watermark": "published", "lineage_advanced": True,
                "timings": {"total_us": 9},
            },
        }
        first = adapter._event_metric(event)
        second = adapter._event_metric(event)
        self.assertTrue(first["root"])
        self.assertFalse(second["root"])
        self.assertEqual(first["commit"], commit)
        self.assertEqual(first["manifest"], manifest)

    def test_fork_completion_uses_runtime_children(self):
        event = {"children": [{
            "create_us": 5, "load_us": 10, "done_us": 20,
            "done": True, "stopped": True, "stop_error": None,
            "store_bytes": 30, "timings": {"snapshot_load_us": 2},
        }]}
        metric = {"status": "ok"}
        RuntimeFcAdapter._fork_metric(event, {
            "family_serve": None, "timings": {"validate_us": 3},
        }, metric)
        self.assertEqual(metric["status"], "ok")
        self.assertEqual(metric["store_bytes_delta"], 30)
        self.assertEqual(metric["children"][0]["create_us"], 5)
        self.assertEqual(metric["children"][0]["done_us"], 20)
        self.assertEqual(metric["children"][0]["timings"]["snapshot_load_us"], 2)
        self.assertEqual(metric["timings"]["validate_us"], 3)

    def test_cumulative_row_uses_event_time_receipt_sample(self):
        class Adapter:
            name = "agentvfs-fc"
            cfg = {"instance": "i", "shape": "linear"}

            def __init__(self, run_dir):
                self.cfg = {**self.cfg, "run_dir": Path(run_dir)}

            def cumulative_store_paths(self):
                return [Path("/store")]

            def cumulative_store_split(self):
                return 1, 2, "receipt"

        with tempfile.TemporaryDirectory(dir="/mnt/disk/p5t") as tmp:
            run_dir = Path(tmp) / "cell"
            run_dir.mkdir()
            adapter = Adapter(run_dir)
            harness._cumulative_row(adapter, 7, "checkpoint", {
                "total": 11, "fs": 4, "mem": 7,
            })
            with (Path(tmp) / "cumulative.csv").open() as handle:
                rows = list(csv.DictReader(handle))
            self.assertEqual(rows, [{
                "arm": "agentvfs-fc", "instance": "i", "shape": "linear",
                "seq": "7", "verb": "checkpoint", "total_store_bytes": "11",
                "fs_store_bytes": "4", "mem_store_bytes": "7",
                "split_note": "receipt",
            }])


if __name__ == "__main__":
    unittest.main()
