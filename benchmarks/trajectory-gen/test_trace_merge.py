#!/usr/bin/env python3
"""Merge-converter test: synthetic pi session + synthetic tracer harvest.

Run: python3 benchmarks/trajectory-gen/test_trace_merge.py
"""
import hashlib
import json
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from session_trace_to_replay import merge  # noqa: E402
from test_converter import build_session  # noqa: E402


def sha(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def build_trace(tmp: Path) -> Path:
    trace = tmp / "trace"
    shadow = trace / "shadow" / "k"
    shadow.mkdir(parents=True)
    v1 = b"print('a')\n"
    v2 = b"print('b')\n"
    fx = b"print(1)\n"  # same content as the session's own write step
    (shadow / "1").write_bytes(v1)
    (shadow / "2").write_bytes(v2)
    (shadow / "3").write_bytes(fx)
    events = [
        # preamble (container bring-up, before the first tool call at 1006)
        {"ts": 100.0, "kind": "read", "pid": 1, "comm": "cat",
         "path": "/etc/hostname", "count": 1},
        # inside the first exec window (1006-1008): read + shadowed write
        {"ts": 1007.0, "kind": "read", "pid": 1, "comm": "cat",
         "path": "/testbed/README.md", "count": 3},
        {"ts": 1007.5, "kind": "write", "pid": 1, "comm": "bash",
         "path": "/testbed/generated.py", "size": len(v1),
         "sha256": sha(v1), "shadow": "k/1"},
        # inside the session write's window (1018-1019): v2 -> edit chain,
        # plus a traced write of the session's own path (must dedup),
        # a modify (stats only) and an exec (skipped, counted)
        {"ts": 1018.5, "kind": "write", "pid": 1, "comm": "bash",
         "path": "/testbed/generated.py", "size": len(v2),
         "sha256": sha(v2), "shadow": "k/2"},
        {"ts": 1018.6, "kind": "write", "pid": 1, "comm": "bash",
         "path": "/testbed/fix.py", "size": len(fx),
         "sha256": sha(fx), "shadow": "k/3"},
        {"ts": 1018.7, "kind": "modify", "pid": 1, "comm": "touch",
         "path": "/testbed/touch", "count": 1},
        {"ts": 1018.8, "kind": "exec", "pid": 1, "comm": "sed",
         "argv": ["sed", "-i", "s/a/b/", "/testbed/generated.py"]},
        # after the last session step (1032): unshadowed write + read
        {"ts": 1032.5, "kind": "write", "pid": 1, "comm": "dd",
         "path": "/big.bin", "size": 5_000_000, "sha256": None},
        {"ts": 1033.0, "kind": "read", "pid": 1, "comm": "cat",
         "path": "/opt/x", "count": 1},
        {"ts": 1033.5, "kind": "mark", "label": "agent_end"},
        # verifier-phase pollution: minutes past the session end -> cut
        {"ts": 2000.0, "kind": "write", "pid": 9, "comm": "bash",
         "path": "/verifier-wrote-this", "size": 3,
         "sha256": sha(b"x\n"), "shadow": "k/9"},
        {"ts": 2001.0, "kind": "read", "pid": 9, "comm": "cat",
         "path": "/verifier-read", "count": 1},
    ]
    (shadow / "9").write_bytes(b"x\n")
    with open(trace / "events.jsonl", "w") as f:
        for ev in events:
            f.write(json.dumps(ev) + "\n")
    return trace


def main():
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        session = build_session(tmp)
        trace = build_trace(tmp)

        steps, stats = merge(str(session), trace, materialize_content=True)
        for st in steps:
            assert not any(k.startswith("_") for k in st), st

        flat = [(s["kind"], s.get("path") or s.get("command") or s.get("phase"))
                for s in steps]
        assert flat == [
            ("marker", "setup"),
            ("read", "/etc/hostname"),
            ("marker", "agent"),
            ("think", None),
            ("exec", "ls /testbed"),
            ("write", "/testbed/generated.py"),
            ("read", "/testbed/README.md"),
            ("think", None),
            ("read", "/testbed/x.py"),
            ("think", None),
            ("write", "/testbed/fix.py"),
            ("edit", "/testbed/generated.py"),
            ("edit", "/testbed/x.py"),
            ("think", None),
            ("edit", "/testbed/x.py"),
            ("think", None),
            ("exec", "echo done"),
            ("think", None),
            ("exec", "grep -rE '--include=*.py' -- foo /testbed/src"),
            ("exec", "find /testbed -name '*.c'"),
            ("exec", "ls -la /testbed"),
            ("write", "/big.bin"),
            ("read", "/opt/x"),
        ], json.dumps(flat, indent=1)

        gen_w = steps[5]
        assert gen_w["source"] == "trace" and gen_w["content"] == "print('a')\n"
        rd = steps[6]
        assert rd["source"] == "trace" and rd["count"] == 3
        fix = steps[10]
        assert fix.get("source") is None  # session step, not trace
        gen_e = steps[11]
        assert gen_e["source"] == "trace" and "unified_diff" in gen_e
        assert "-print('a')" in gen_e["unified_diff"]
        assert "+print('b')" in gen_e["unified_diff"]
        big = steps[21]
        assert big["source"] == "trace" and big["content_ref"] is None
        assert big["size"] == 5_000_000

        # the traced duplicate of the session's own write was deduped
        assert sum(1 for s in steps if s.get("path") == "/testbed/fix.py") == 1
        assert stats["n_trace_dedup"] == 1
        # verifier-phase events (minutes past the session end) are cut
        assert not any("verifier" in str(s.get("path", "")) for s in steps)
        assert stats["n_trace_tail_dropped"] == 2
        assert stats["n_trace_read"] == 3
        assert stats["n_trace_write_edit"] == 3
        assert stats["n_trace_exec_skipped"] == 1
        assert stats["n_trace_modify"] == 1
        assert stats["n_marker"] == 2
        assert stats["n_steps"] == len(steps)

        # CLI end-to-end
        out = tmp / "merged.jsonl"
        r = subprocess.run(
            [sys.executable, str(HERE / "session_trace_to_replay.py"),
             str(session), "--trace", str(trace), "--out", str(out)],
            capture_output=True, text=True,
        )
        assert r.returncode == 0, r.stderr
        lines = out.read_text().strip().split("\n")
        assert len(lines) == len(steps)
        cli_stats = json.loads(r.stderr)
        assert cli_stats["n_trace_dedup"] == 1

    print("test_trace_merge: all assertions passed")


if __name__ == "__main__":
    main()
