#!/usr/bin/env python3
"""Converter test: synthetic OSWorld capture -> expected replay steps.

Run: python3 benchmarks/osworld-gen/test_converter.py

Builds a fake task dir (traj.jsonl + trace/events.jsonl + shadow store +
sync.json) and checks osw_trace_to_replay.convert output: phase split,
clock-offset attribution, exec decoding (argv + bash base64), read steps,
write-then-edit derivation from shadow versions, binary fallback.
"""
import base64
import json
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from osw_trace_to_replay import convert  # noqa: E402


def write_jsonl(path, rows):
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path, "w") as f:
        for r in rows:
            f.write(json.dumps(r) + "\n")


def build_fixture(root: Path):
    # guest clock runs 5s ahead of host clock
    offset = 5.0
    host = {"setup": 1000.0, "agent_start": 1010.0, "step1": 1020.0,
            "step2": 1030.0, "eval_start": 1040.0}

    write_jsonl(root / "traj.jsonl", [
        {"step_num": 1, "host_ts": host["step1"], "think_s": 2.0,
         "action": {"type": "click", "x": 100, "y": 200}, "act_s": 0.5,
         "response": "r1", "reward": 0.0, "done": False, "info": {}},
        {"step_num": 2, "host_ts": host["step2"], "think_s": 1.5,
         "action": "DONE", "act_s": 0.0,
         "response": "r2", "reward": 0.0, "done": True, "info": {}},
    ])
    (root / "sync.json").write_text(json.dumps({"marks": [
        {"label": "agent_start", "host_ts": host["agent_start"]},
        {"label": "eval_start", "host_ts": host["eval_start"]},
    ]}))

    # shadow store: two text versions of notes.txt, one binary png
    def shadow(path_key, seq, data: bytes):
        d = root / "trace" / "shadow" / path_key
        d.mkdir(parents=True, exist_ok=True)
        (d / str(seq)).write_bytes(data)
        return f"{path_key}/{seq}"

    v1 = shadow("k_notes", 1, b"hello\n")
    v2 = shadow("k_notes", 2, b"hello\nworld\n")
    binv = shadow("k_img", 1, b"\x89PNG\x00\x01")

    g = lambda h: h + offset  # host ts -> guest ts
    events = [
        # setup phase (before agent_start)
        {"ts": g(1005.0), "kind": "exec", "pid": 10, "comm": "bash",
         "argv": ["apt-get", "update"]},
        {"ts": g(1010.0), "kind": "mark", "label": "agent_start"},
        # step 1 window (agent_start, step1]
        {"ts": g(1015.0), "kind": "exec", "pid": 20, "comm": "bash",
         "command_b64": base64.b64encode(b"cd ~/Desktop && ls").decode(),
         "cwd_b64": base64.b64encode(b"/home/user").decode()},
        {"ts": g(1016.0), "kind": "read", "pid": 20, "comm": "bash",
         "path": "/home/user/Desktop/music.mp3", "count": 3},
        {"ts": g(1018.0), "kind": "write", "pid": 30, "comm": "gedit",
         "path": "/home/user/notes.txt", "size": 6,
         "shadow": v1, "sha256": "a"},
        # step 2 window (step1, step2]
        {"ts": g(1025.0), "kind": "write", "pid": 30, "comm": "gedit",
         "path": "/home/user/notes.txt", "size": 12,
         "shadow": v2, "sha256": "b"},
        {"ts": g(1026.0), "kind": "write", "pid": 31, "comm": "gimp",
         "path": "/home/user/img.png", "size": 5,
         "shadow": binv, "sha256": "c"},
        {"ts": g(1040.0), "kind": "mark", "label": "eval_start"},
        # eval phase
        {"ts": g(1042.0), "kind": "read", "pid": 99, "comm": "getter",
         "path": "/home/user/notes.txt", "count": 1},
    ]
    write_jsonl(root / "trace" / "events.jsonl", events)


def main():
    with tempfile.TemporaryDirectory() as td:
        root = Path(td)
        build_fixture(root)
        steps, stats = convert(root)

    kinds = [s["kind"] for s in steps]
    phases = [s.get("phase") for s in steps if s["kind"] == "marker"]
    assert phases == ["setup", "agent", "eval"], phases

    # setup exec (audit argv form)
    setup_exec = steps[1]
    assert setup_exec["kind"] == "exec" and setup_exec["command"] == "apt-get update", setup_exec

    # think/gui pairing
    assert {"kind": "think", "seconds": 2.0} in steps
    gui = [s for s in steps if s["kind"] == "gui"]
    assert len(gui) == 2 and gui[0]["action"]["type"] == "click"
    assert gui[1]["action"] == "DONE"

    # bash-hook exec decoded
    cmds = [s["command"] for s in steps if s["kind"] == "exec"]
    assert "cd ~/Desktop && ls" in cmds, cmds

    # reads recorded
    reads = [s for s in steps if s["kind"] == "read"]
    assert any(r["path"].endswith("music.mp3") and r["count"] == 3 for r in reads)
    assert any(r["path"].endswith("notes.txt") for r in reads)  # eval-phase read

    # write then edit with unified diff
    notes = [s for s in steps if s.get("path") == "/home/user/notes.txt"
             and s["kind"] in ("write", "edit")]
    assert notes[0] == {"kind": "write", "path": "/home/user/notes.txt",
                        "content": "hello\n"}, notes[0]
    assert notes[1]["kind"] == "edit" and "+world" in notes[1]["unified_diff"], notes[1]

    # binary write falls back to content_b64
    img = [s for s in steps if s.get("path") == "/home/user/img.png"]
    assert img[0]["kind"] == "write"
    assert base64.b64decode(img[0]["content_b64"]) == b"\x89PNG\x00\x01"

    # stats
    assert stats["n_gui"] == 2 and stats["n_think"] == 2
    assert stats["n_exec"] == 2 and stats["n_read"] == 2
    assert stats["n_write"] == 2 and stats["n_edit"] == 1
    assert stats["think_seconds_total"] == 3.5
    assert stats["n_steps"] == len(steps)

    # ordering: setup before agent before eval
    mi = [i for i, s in enumerate(steps) if s["kind"] == "marker"]
    assert mi == sorted(mi)

    print(f"OK: {len(steps)} steps, stats={json.dumps(stats)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
