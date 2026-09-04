#!/usr/bin/env python3
"""Test the osworld-gen step kinds in replay_driver (Phase OSW).

Covers: apply_unified_diff (basic / drifted / multi-hunk / reject), and a
full local driver run over a synthetic OSWorld-format steps file:
marker, think, exec(cwd), write(text / content_b64 / content_ref=null),
edit(unified_diff), read, gui(skip mode).

Run: python3 benchmarks/agent-state/osw_steps_test.py
"""
import base64
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from replay_driver import apply_unified_diff  # noqa: E402

VENV_BIN = "/home/zzh/.venvs/osworld-gen/bin"


def test_diff():
    base = "a\nb\nc\nd\ne\n"
    diff = ("--- f\n+++ f\n@@ -2,3 +2,4 @@\n b\n-c\n+C\n d\n")
    assert apply_unified_diff(base, diff) == "a\nb\nC\nd\ne\n"

    # drifted hunk: stated line 1, actually applies at line 4
    base2 = "x\ny\nz\nalpha\nbeta\n"
    diff2 = ("--- f\n+++ f\n@@ -1,1 +1,1 @@\n-alpha\n+ALPHA\n")
    assert apply_unified_diff(base2, diff2) == "x\ny\nz\nALPHA\nbeta\n"

    # two hunks
    diff3 = ("--- f\n+++ f\n@@ -1,1 +1,1 @@\n-a\n+A\n@@ -5,1 +5,1 @@\n-e\n+E\n")
    assert apply_unified_diff(base, diff3) == "A\nb\nc\nd\nE\n"

    try:
        apply_unified_diff(base, "--- f\n+++ f\n@@ -1,1 +1,1 @@\n-NOSUCH\n+X\n")
        raise AssertionError("expected ValueError")
    except ValueError:
        pass
    print("apply_unified_diff OK")


def test_driver_run():
    with tempfile.TemporaryDirectory() as td:
        ws = Path(td) / "ws"
        (ws / "sub").mkdir(parents=True)
        rd = Path(td) / "run"
        target = ws / "notes.txt"
        steps = [
            {"kind": "marker", "phase": "setup"},
            {"kind": "think", "seconds": 5.0},  # think_cap=0 -> skipped
            {"kind": "exec", "command": "pwd > cwd.txt", "cwd": str(ws / "sub")},
            {"kind": "write", "path": str(target), "content": "hello\n"},
            {"kind": "write", "path": str(ws / "bin.dat"),
             "content_b64": base64.b64encode(b"\x00\x01\x02").decode()},
            {"kind": "write", "path": str(ws / "too-big.bin"), "size": 10 ** 9,
             "sha256": "x", "content_ref": None},
            {"kind": "marker", "phase": "agent"},
            {"kind": "edit", "path": str(target),
             "unified_diff": "--- f\n+++ f\n@@ -1,1 +1,2 @@\n hello\n+world\n"},
            {"kind": "read", "path": str(target), "count": 2},
            {"kind": "read", "path": str(ws / "missing.txt"), "count": 1},
            {"kind": "gui", "action": "import pyautogui\npyautogui.click(1, 2)",
             "step": 1, "orig_duration_s": 1.0},
        ]
        steps_p = Path(td) / "steps.jsonl"
        steps_p.write_text("\n".join(json.dumps(s) for s in steps) + "\n")
        env = dict(os.environ)
        env["AGENTSTATE_CONDA_ENV"] = VENV_BIN
        r = subprocess.run(
            [sys.executable, str(HERE / "replay_driver.py"), str(steps_p),
             "--workspace", str(ws), "--run-dir", str(rd), "--gui-mode", "skip"],
            env=env, capture_output=True, text=True, timeout=300)
        assert r.returncode == 0, r.stderr[-2000:]

        assert (ws / "sub" / "cwd.txt").read_text().strip() == str(ws / "sub")
        assert target.read_text() == "hello\nworld\n"
        assert (ws / "bin.dat").read_bytes() == b"\x00\x01\x02"
        assert not (ws / "too-big.bin").exists()
        assert "PHASE setup" in r.stderr and "PHASE agent" in r.stderr

        rows = (rd / "steps-log.csv").read_text().splitlines()
        kinds = [row.split(",")[3] for row in rows[1:]]
        assert kinds == ["marker", "think", "exec", "write", "write", "write",
                         "marker", "edit", "read", "read", "gui"], kinds
        # the missing-file read records rc=1 but does not stop the run
        rcs = [row.split(",")[-1] for row in rows[1:]]
        assert rcs[9] == "1" and rcs[-1] == "0", rcs
        print(f"driver run OK: {len(rows) - 1} steps logged, rcs={rcs}")


if __name__ == "__main__":
    test_diff()
    test_driver_run()
    print("ALL OK")
