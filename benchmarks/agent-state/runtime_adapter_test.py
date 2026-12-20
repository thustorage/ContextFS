#!/usr/bin/env python3
import csv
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
            "load_us": 10, "done_us": 20, "done": True, "stopped": True,
            "stop_error": None, "store_bytes": 30,
        }]}
        metric = {"status": "ok"}
        RuntimeFcAdapter._fork_metric(event, {"family_serve": None}, metric)
        self.assertEqual(metric["status"], "ok")
        self.assertEqual(metric["store_bytes_delta"], 30)
        self.assertEqual(metric["children"][0]["done_us"], 20)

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
