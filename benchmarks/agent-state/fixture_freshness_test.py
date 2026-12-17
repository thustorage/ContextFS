#!/usr/bin/env python3
import hashlib
import os
import sys
import tempfile
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import adapters_automationbench as ab  # noqa: E402
from adapters_automationbench import AbFcAdapter, FcAgentvfsAdapter  # noqa: E402


def _write(path, content=None):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes((content or path.name).encode())
    return path


def main():
    with tempfile.TemporaryDirectory(prefix="pando-fixture-freshness-") as root:
        root = Path(root)
        iid = "sales.qualify_lead"
        here = root / "benchmarks/agent-state"
        gen = root / "benchmarks/automationbench-gen"
        state_inputs = [
            _write(here / "replay_driver.py"),
            _write(here / "guest-init-automationbench.sh"),
            _write(here / "annotate.py"),
            _write(here / "rbapply.c"),
            _write(gen / "ab_playback.py"),
            _write(gen / "tasks" / f"{iid}.json"),
            _write(gen / "frozen" / f"{iid}.steps.jsonl"),
        ]
        digest = "".join(
            f"{hashlib.sha256(p.read_bytes()).hexdigest()}  {p}\n"
            for p in state_inputs)
        fixture = root / "fixture"
        fixture.mkdir()
        boot = fixture / "boot-dax.rafs"
        boot.write_bytes(b"stale but non-empty")
        boot.touch()
        future = boot.stat().st_mtime + 86400
        os.utime(boot, (future, future))
        adapter = AbFcAdapter({
            "instance": iid, "shape": "fanout",
            "run_dir": root / "run", "think_cap": 0,
            "mirror": str(root), "driver": str(root),
        })
        adapter._fixture_dir = lambda: fixture
        adapter._dax = lambda: True
        adapter._build_fixture = mock.Mock()
        with mock.patch.object(FcAgentvfsAdapter, "prepare", lambda self: None), \
                mock.patch.object(ab, "HERE", here), \
                mock.patch.object(ab, "REPO", root), \
                mock.patch.object(ab, "TASK_DEFS", gen / "tasks"):
            adapter.prepare()
        assert adapter._build_fixture.call_count == 1, (
            "a newer mtime hid the missing input digest",
            adapter._build_fixture.call_count)

        current = root / "fixture-current"
        current.mkdir()
        (current / "boot-dax.rafs").write_bytes(b"fresh fixture")
        (current / ".input-sha256").write_text(digest)
        adapter2 = AbFcAdapter({
            "instance": iid, "shape": "fanout",
            "run_dir": root / "run2", "think_cap": 0,
            "mirror": str(root), "driver": str(root),
        })
        adapter2._fixture_dir = lambda: current
        adapter2._dax = lambda: True
        adapter2._build_fixture = mock.Mock()
        with mock.patch.object(FcAgentvfsAdapter, "prepare", lambda self: None), \
                mock.patch.object(ab, "HERE", here), \
                mock.patch.object(ab, "REPO", root), \
                mock.patch.object(ab, "TASK_DEFS", gen / "tasks"):
            adapter2.prepare()
        assert adapter2._build_fixture.call_count == 0, (
            "matching input digest rebuilt the fixture",
            adapter2._build_fixture.call_count)
    print("PASS stale fixture is rebuilt even when its mtime is newer; "
          "matching input digest is reused")


if __name__ == "__main__":
    main()
