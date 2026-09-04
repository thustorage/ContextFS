#!/usr/bin/env python3
"""osw_trace_to_replay: convert a captured OSWorld task run into the extended
replay trajectory format (<task>.steps.jsonl), the OSWorld counterpart of
trajectory-gen/pi_session_to_replay.py.

Input layout (produced by generate.py) under <task_dir>:
  traj.jsonl              host-side step log; one JSON per line:
      {"step_num", "action_timestamp", "host_ts", "action", "response",
       "reward", "done", "info", "screenshot_sha256", "think_s", "act_s"}
  trace/events.jsonl      guest tracer events (see guest/osw_trace.py docstring)
  trace/shadow/<key>/<n>  raw content versions of written files
  sync.json               {"marks": [{"label", "host_ts"}]} for clock offset

Output steps (superset of the trajectory-gen schema):
  {"kind": "marker", "phase": "setup"|"agent"|"eval"}
  {"kind": "think", "seconds": float}
  {"kind": "gui", "action": {...}, "orig_duration_s": float, "step": int}
  {"kind": "exec", "command": str, "pid": int, "comm": str}
  {"kind": "read", "path": str, "count": int}
  {"kind": "write", "path": str, "content": str}                 # text, first version
  {"kind": "write", "path": str, "content_b64": str}             # binary / large
  {"kind": "edit", "path": str, "unified_diff": str,
   "old_sha256": str, "new_sha256": str}
  {"kind": "write", "path": str, "size": int, "sha256": str,
   "content_ref": None}                                          # over shadow cap

Clock alignment: guest events carry guest-clock ts; traj steps carry host_ts.
The offset is derived from phase marks (guest mark ts vs host_ts recorded when
the mark was issued) and applied linearly; per-step attribution of guest
effects is therefore approximate to within clock skew (~1s).
"""
import base64
import difflib
import hashlib
import json
import shlex
from pathlib import Path

INLINE_CAP = 256 * 1024  # inline text content up to this many bytes


def _load_jsonl(path):
    if not path.exists():
        return []
    with open(path) as f:
        return [json.loads(line) for line in f if line.strip()]


def _sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _decode_text(data: bytes):
    try:
        return data.decode("utf-8")
    except UnicodeDecodeError:
        return None


def _content_step(path, data: bytes):
    text = _decode_text(data) if len(data) <= INLINE_CAP else None
    if text is not None:
        return {"kind": "write", "path": path, "content": text}
    return {"kind": "write", "path": path,
            "content_b64": base64.b64encode(data).decode()}


def _edit_step(path, old: bytes, new: bytes):
    old_t = _decode_text(old)
    new_t = _decode_text(new)
    step = {"kind": "edit", "path": path,
            "old_sha256": _sha256(old), "new_sha256": _sha256(new)}
    if old_t is not None and new_t is not None and len(new) <= INLINE_CAP:
        diff = "".join(difflib.unified_diff(
            old_t.splitlines(keepends=True), new_t.splitlines(keepends=True),
            fromfile=path, tofile=path))
        step["unified_diff"] = diff
    else:
        step["kind"] = "write"
        step["content_b64"] = base64.b64encode(new).decode()
        del step["old_sha256"]
    return step


def _clock_offset(events, sync_marks):
    """Match guest mark events to host mark records by label order."""
    guest_marks = [(e["label"], e["ts"]) for e in events if e.get("kind") == "mark"]
    offsets = []
    used = 0
    for m in sync_marks:
        for i in range(used, len(guest_marks)):
            if guest_marks[i][0] == m["label"]:
                offsets.append(guest_marks[i][1] - m["host_ts"])
                used = i + 1
                break
    if not offsets:
        return 0.0
    return sum(offsets) / len(offsets)


def _exec_command(ev):
    if "argv" in ev:
        return shlex.join(ev["argv"])
    if "command_b64" in ev:
        return base64.b64decode(ev["command_b64"]).decode("utf-8", "replace")
    return ev.get("comm", "?")


def _exec_step(ev):
    st = {"kind": "exec", "command": _exec_command(ev),
          "pid": ev.get("pid"), "comm": ev.get("comm", "?"),
          "_ts": ev.get("ts", 0)}
    if ev.get("cwd_b64"):
        st["cwd"] = base64.b64decode(ev["cwd_b64"]).decode("utf-8", "replace")
    return st


def _effect_steps(events, shadow_dir, stats):
    """Convert guest events into ordered effect steps. Every returned step
    carries "_ts" (guest clock) for the caller's bucket assignment."""
    steps = []
    versions = {}  # path -> [(seq, shadow_ref, sha256, size)]
    for ev in sorted(events, key=lambda e: e.get("ts", 0)):
        kind = ev.get("kind")
        if kind == "exec":
            steps.append(_exec_step(ev))
            stats["n_exec"] += 1
        elif kind == "read":
            steps.append({"kind": "read", "path": ev["path"],
                          "count": ev.get("count", 1), "_ts": ev.get("ts", 0)})
            stats["n_read"] += 1
        elif kind == "modify":
            stats["n_modify"] += 1
        elif kind == "write":
            ref = ev.get("shadow")
            if ref:
                versions.setdefault(ev["path"], []).append(
                    (int(ref.rsplit("/", 1)[1]), ref, ev.get("sha256"), ev))
            else:
                steps.append({"kind": "write", "path": ev["path"],
                              "size": ev.get("size"), "sha256": ev.get("sha256"),
                              "content_ref": None, "_ts": ev.get("ts", 0)})
                stats["n_write"] += 1
    # versions -> write (first) + edit (subsequent), placed in event order;
    # consecutive versions with identical content are touch-noise, skip them
    for path, vers in versions.items():
        vers.sort()
        prev_data = None
        prev_sha = None
        for _seq, ref, sha, ev in vers:
            if sha is not None and sha == prev_sha:
                continue
            shadow_file = shadow_dir / ref
            if not shadow_file.exists():
                # shadow fetch failed or over budget: keep the record
                st = {"kind": "write", "path": path, "size": ev.get("size"),
                      "sha256": sha, "content_ref": None, "_ts": ev.get("ts", 0)}
                stats["n_write"] += 1
                steps.append(st)
                continue
            data = shadow_file.read_bytes()
            if prev_data is None:
                st = _content_step(path, data)
                stats["n_write"] += 1
            else:
                st = _edit_step(path, prev_data, data)
                stats["n_edit"] += 1
            st["_ts"] = ev.get("ts", 0)
            steps.append(st)
            prev_data = data
            prev_sha = sha if sha is not None else _sha256(data)
    steps.sort(key=lambda s: s.get("_ts", 0))
    return steps


def convert(task_dir):
    """Convert one captured task dir. Returns (steps, stats)."""
    task_dir = Path(task_dir)
    traj = _load_jsonl(task_dir / "traj.jsonl")
    events = _load_jsonl(task_dir / "trace" / "events.jsonl")
    shadow_dir = task_dir / "trace" / "shadow"
    sync = {}
    sync_path = task_dir / "sync.json"
    if sync_path.exists():
        sync = json.loads(sync_path.read_text())
    offset = _clock_offset(events, sync.get("marks", []))

    mark_ts = {}
    for e in events:
        if e.get("kind") == "mark":
            mark_ts[e["label"]] = e["ts"] - offset  # host-clock equivalent

    agent_start = mark_ts.get("agent_start", float("-inf"))
    eval_start = mark_ts.get("eval_start", float("inf"))

    stats = {"n_think": 0, "n_gui": 0, "n_exec": 0, "n_read": 0,
             "n_modify": 0, "n_write": 0, "n_edit": 0,
             "think_seconds_total": 0.0}

    # Effect steps are derived globally (so write->edit chains survive across
    # step/phase boundaries), then assigned to buckets by adjusted ts.
    plain = [e for e in events if e.get("kind") != "mark"]
    effects = _effect_steps(plain, shadow_dir, stats)
    for st in effects:
        st["_hts"] = st.pop("_ts", 0) - offset

    def bucket(lo, hi):
        # steps already emitted by an earlier bucket() call have "_hts" popped
        out = [s for s in effects if "_hts" in s and lo < s["_hts"] <= hi]
        for s in out:
            s.pop("_hts")
        return out

    steps = []
    setup_lo = float("-inf")
    setup = bucket(setup_lo, agent_start)
    if setup:
        steps.append({"kind": "marker", "phase": "setup"})
        steps.extend(setup)

    steps.append({"kind": "marker", "phase": "agent"})
    prev = agent_start if agent_start != float("-inf") else float("-inf")
    for i, rec in enumerate(traj):
        hi = traj[i + 1]["host_ts"] if i + 1 < len(traj) else eval_start
        if rec.get("think_s") is not None:
            steps.append({"kind": "think", "seconds": round(rec["think_s"], 3)})
            stats["n_think"] += 1
            stats["think_seconds_total"] += rec["think_s"]
        if rec.get("action") not in (None, ""):
            gui = {"kind": "gui", "action": rec["action"],
                   "orig_duration_s": rec.get("act_s"),
                   "step": rec.get("step_num")}
            if rec.get("screenshot_sha256"):
                gui["screenshot_sha256"] = rec["screenshot_sha256"]
                gui["screenshot_file"] = rec.get("screenshot_file")
            steps.append(gui)
            stats["n_gui"] += 1
        steps.extend(bucket(prev, hi))
        prev = hi
    stats["think_seconds_total"] = round(stats["think_seconds_total"], 3)

    eval_bucket = bucket(max(eval_start, prev), float("inf"))
    if eval_bucket:
        steps.append({"kind": "marker", "phase": "eval"})
        steps.extend(eval_bucket)

    stats["n_steps"] = len(steps)
    return steps, stats


def main():
    import sys
    if len(sys.argv) != 3:
        print("usage: osw_trace_to_replay.py <task_dir> <out_prefix>")
        return 2
    task_dir, out_prefix = sys.argv[1], sys.argv[2]
    steps, stats = convert(task_dir)
    with open(out_prefix + ".steps.jsonl", "w") as f:
        for st in steps:
            f.write(json.dumps(st, ensure_ascii=False) + "\n")
    print(json.dumps(stats, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
