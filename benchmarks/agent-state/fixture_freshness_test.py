#!/usr/bin/env python3
import os
import sys
import tempfile
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
from adapters_automationbench import AbFcAdapter, FcAgentvfsAdapter  # noqa: E402


def main():
    with tempfile.TemporaryDirectory(prefix="pando-fixture-freshness-") as root:
        root = Path(root)
        fixture = root / "fixture"
        fixture.mkdir()
        boot = fixture / "boot-dax.rafs"
        boot.write_bytes(b"stale but non-empty")
        boot.touch()
        future = boot.stat().st_mtime + 86400
        os.utime(boot, (future, future))
        adapter = AbFcAdapter({
            "instance": "sales.qualify_lead", "shape": "fanout",
            "run_dir": root / "run", "think_cap": 0,
            "mirror": str(root), "driver": str(root),
        })
        adapter._fixture_dir = lambda: fixture
        adapter._dax = lambda: True
        adapter._build_fixture = mock.Mock()
        with mock.patch.object(FcAgentvfsAdapter, "prepare", lambda self: None):
            adapter.prepare()
        assert adapter._build_fixture.call_count == 1, (
            "a newer mtime hid the missing input digest", adapter._build_fixture.call_count)
    print("PASS stale fixture is rebuilt even when its mtime is newer")


if __name__ == "__main__":
    main()
