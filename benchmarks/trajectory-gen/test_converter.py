#!/usr/bin/env python3
"""Converter test: synthetic pi session -> expected replay steps.

Run: python3 benchmarks/trajectory-gen/test_converter.py

Timestamp semantics under test (verified against a real pi session):
- assistant message.timestamp (Unix ms) = stream START
- assistant entry ISO timestamp = persist time ~ stream END (~ tool start)
- think time = entry ISO ts - message ts; tool duration = result ts - entry ts
"""
import json
import subprocess
import sys
import tempfile
from datetime import datetime, timezone
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from pi_session_to_replay import convert, load_branch  # noqa: E402


def iso(ms):
    return (
        datetime.fromtimestamp(ms / 1000, tz=timezone.utc)
        .isoformat(timespec="milliseconds")
        .replace("+00:00", "Z")
    )


def msg(id_, parent, role, ts, entry_ts=None, **kw):
    m = {"role": role, "timestamp": ts, **kw}
    return {
        "type": "message",
        "id": id_,
        "parentId": parent,
        "timestamp": iso(entry_ts if entry_ts is not None else ts),
        "message": m,
    }


def assistant(id_, parent, stream_start, stream_end, calls):
    content = [{"type": "text", "text": "working..."}]
    content += [
        {"type": "toolCall", "id": cid, "name": name, "arguments": args}
        for cid, name, args in calls
    ]
    return msg(id_, parent, "assistant", stream_start, entry_ts=stream_end, content=content)


def tool_result(id_, parent, ts, call_id, tool):
    return msg(
        id_,
        parent,
        "toolResult",
        ts,
        toolCallId=call_id,
        toolName=tool,
        content=[{"type": "text", "text": "ok"}],
        isError=False,
    )


def build_session(tmp):
    header = {
        "type": "session",
        "version": 3,
        "id": "test-uuid",
        "timestamp": "2026-08-06T00:00:00.000Z",
        "cwd": "/testbed",
    }
    entries = [
        msg("e1", None, "user", 1_000_000, content="solve the issue"),
        # bash call: 5 s LLM stream, then 2 s tool execution
        assistant("e2", "e1", 1_001_000, 1_006_000, [("c1", "bash", {"command": "ls /testbed"})]),
        tool_result("e3", "e2", 1_008_000, "c1", "bash"),
        # read (read-only, dropped): 3 s LLM stream, 1 s execution
        assistant("e4", "e3", 1_009_000, 1_012_000, [("c2", "read", {"path": "/testbed/x.py"})]),
        tool_result("e5", "e4", 1_013_000, "c2", "read"),
        # write + edit in one message: 4 s LLM stream (think emitted once);
        # write executes 1 s, edit 0.5 s (chained after write's result)
        assistant(
            "e6",
            "e5",
            1_014_000,
            1_018_000,
            [
                ("c3", "write", {"path": "/testbed/fix.py", "content": "print(1)\n"}),
                (
                    "c4",
                    "edit",
                    {
                        "path": "/testbed/x.py",
                        "oldText": "a = 1",
                        "newText": "a = 2",
                    },
                ),
            ],
        ),
        tool_result("e7", "e6", 1_019_000, "c3", "write"),
        tool_result("e8", "e7", 1_019_500, "c4", "edit"),
        # multi-edit: 2 s LLM stream, 0.5 s execution
        assistant(
            "e9",
            "e8",
            1_020_000,
            1_022_000,
            [
                (
                    "c5",
                    "edit",
                    {
                        "path": "/testbed/x.py",
                        "edits": [
                            {"oldText": "b", "newText": "c"},
                            {"oldText": "d", "newText": "e"},
                        ],
                    },
                )
            ],
        ),
        tool_result("e10", "e9", 1_022_500, "c5", "edit"),
        # malformed calls (rejected by pi's tool validation — no fs effect):
        # edit without path, write without content, bash without command,
        # edit whose only edits entry lacks oldText — 3 s stream, all dropped
        assistant(
            "e11",
            "e10",
            1_023_000,
            1_026_000,
            [
                ("c6", "edit", {"edits": [{"oldText": "x", "newText": "y"}]}),
                ("c7", "write", {"path": "/testbed/z.py"}),
                ("c8", "bash", {}),
                ("c9", "edit", {"path": "/t.py", "edits": [{"oldText": "a"}]}),
            ],
        ),
        tool_result("e12", "e11", 1_026_500, "c6", "edit"),
        # valid call after the malformed ones: its think absorbs their stream time
        assistant(
            "e13",
            "e12",
            1_027_000,
            1_028_000,
            [("c10", "bash", {"command": "echo done"})],
        ),
        tool_result("e14", "e13", 1_028_500, "c10", "bash"),
    ]
    p = tmp / "session.jsonl"
    with p.open("w") as f:
        f.write(json.dumps(header) + "\n")
        for e in entries:
            f.write(json.dumps(e) + "\n")
    return p


def main():
    with tempfile.TemporaryDirectory() as td:
        session = build_session(Path(td))
        header, branch = load_branch(str(session))
        assert header["id"] == "test-uuid"
        assert [e["id"] for e in branch] == [f"e{i}" for i in range(1, 15)]

        steps, stats = convert(branch)
        kinds = [s["kind"] for s in steps]
        assert kinds == [
            "think", "exec",
            "think", "write", "edit",
            "think", "edit",
            "think", "exec",
        ], kinds

        # think gaps: 5 s before exec; 3+4=7 s before write (the dropped
        # read's LLM stream time accumulates); 2 s before the last edit;
        # 3+1=4 s before the final exec (malformed calls' stream time too).
        thinks = [s["seconds"] for s in steps if s["kind"] == "think"]
        assert thinks == [5.0, 7.0, 2.0, 4.0], thinks

        ex = steps[1]
        assert ex["command"] == "ls /testbed" and ex["orig_duration_s"] == 2.0
        wr = steps[3]
        assert wr["path"] == "/testbed/fix.py" and wr["content"] == "print(1)\n"
        assert wr["orig_duration_s"] == 1.0
        ed = steps[4]
        assert ed["edits"] == [{"oldText": "a = 1", "newText": "a = 2"}]
        assert ed["orig_duration_s"] == 0.5
        ed2 = steps[6]
        assert ed2["edits"] == [
            {"oldText": "b", "newText": "c"},
            {"oldText": "d", "newText": "e"},
        ]
        assert ed2["orig_duration_s"] == 0.5

        assert stats["n_exec"] == 2 and stats["n_write"] == 1
        assert stats["n_edit"] == 2 and stats["n_think"] == 4
        assert stats["n_readonly_dropped"] == 1
        assert stats["n_malformed_dropped"] == 4
        assert stats["think_seconds_total"] == 18.0

        # --include-readonly keeps the read as a tool step
        steps_ro, stats_ro = convert(branch, include_readonly=True)
        kinds_ro = [s["kind"] for s in steps_ro]
        assert kinds_ro == [
            "think", "exec",
            "think", "tool",
            "think", "write", "edit",
            "think", "edit",
            "think", "exec",
        ], kinds_ro
        assert steps_ro[3]["tool"] == "read"
        # read's stream time is emitted separately now: 5, 3, 4, 2, 4
        thinks_ro = [s["seconds"] for s in steps_ro if s["kind"] == "think"]
        assert thinks_ro == [5.0, 3.0, 4.0, 2.0, 4.0], thinks_ro
        assert stats_ro["n_malformed_dropped"] == 4

        # CLI end-to-end
        out = Path(td) / "out.jsonl"
        r = subprocess.run(
            [sys.executable, str(HERE / "pi_session_to_replay.py"), str(session),
             "--out", str(out)],
            capture_output=True,
            text=True,
        )
        assert r.returncode == 0, r.stderr
        lines = out.read_text().strip().split("\n")
        assert len(lines) == len(steps)
        cli_stats = json.loads(r.stderr)
        assert cli_stats["session_id"] == "test-uuid"

    print("test_converter: all assertions passed")


if __name__ == "__main__":
    main()
