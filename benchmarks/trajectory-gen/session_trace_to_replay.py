#!/usr/bin/env python3
"""session_trace_to_replay: merge a pi session with the in-container fs/exec
trace into one replay trajectory (<iid>.steps.jsonl), the full-I/O counterpart
of pi_session_to_replay.py.

Inputs:
  session                 pi session JSONL (see pi_session_to_replay.py)
  --trace TRACE_DIR       tracer harvest: events.jsonl + shadow/<key>/<seq>
                          (osworld-gen/guest/osw_trace.py running in the
                          instance container during the pi run)

Output steps (superset of pi_session_to_replay.py):
  marker — {"kind":"marker","phase":"setup"|"agent"}   phase boundaries
  think/exec/write/edit/read — the session steps (read-only calls kept)
  read   — {"kind":"read","path":P,"count":N,"source":"trace"}
  write/edit — shadow-content steps, same schema as osw_trace_to_replay.py,
          plus "source":"trace"

Merge policy:
- Session tool steps carry host-epoch windows (_ts/_end) from the session
  timestamps; trace events carry the same clock (containers share the host
  clock), so attribution is direct and approximate to within ~1 s.
- Trace effects are bucketed to the session step whose window closes after
  them; they are emitted AFTER that step, so at replay the recorded content
  lands on top of whatever the replayed command produced (deterministic end
  state; for network-off replay of e.g. pip installs the recorded writes are
  the ONLY source of the installed bytes).
- A trace write/edit is DEDUPED when the same bucket already holds a session
  write/edit step for the same path (the pi write/edit tools are the
  authoritative record of their own effects).
- Traced exec events are not emitted as steps (the parent bash command
  replays its own subprocesses); they are counted in stats.
- Traced reads are emitted with "source":"trace": the replay driver skips
  them by default (the replayed command re-reads on its own) but they are
  part of the frozen I/O record and feed the fidelity gate.
- modify events (touch noise) are counted in stats only.

Known gaps (recorded, not fixed here): file deletions and renames are not
captured by the tracer (fanotify EVENT_MASK is ACCESS|MODIFY|CLOSE_WRITE) —
they replay through the causing bash command itself.

Usage: session_trace_to_replay.py SESSION --trace TRACE_DIR [--out STEPS]
"""
import argparse
import json
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
# appended, not prepended: osworld-gen module names collide with this dir's
sys.path.append(str(HERE.parent / "osworld-gen"))

from osw_trace_to_replay import _effect_steps, _load_jsonl  # noqa: E402
from pi_session_to_replay import convert, load_branch  # noqa: E402


def merge(session_path, trace_dir, include_readonly=True):
    _, branch = load_branch(str(session_path))
    session_steps, stats = convert(
        branch, include_readonly=include_readonly, with_ts=True
    )

    trace_dir = Path(trace_dir)
    events = _load_jsonl(trace_dir / "events.jsonl")
    shadow_dir = trace_dir / "shadow"
    trace_stats = {
        "n_exec": 0, "n_read": 0, "n_modify": 0, "n_write": 0, "n_edit": 0,
    }
    plain = [e for e in events if e.get("kind") != "mark"]
    effects = _effect_steps(plain, shadow_dir, trace_stats)
    n_trace_exec = sum(1 for s in effects if s["kind"] == "exec")
    effects = [s for s in effects if s["kind"] != "exec"]

    out = []
    n_dedup = 0
    n_trace_read = 0
    n_trace_write = 0

    def drain(hi, dedup_paths):
        """Pop effect steps with _ts <= hi, deduped against dedup_paths."""
        nonlocal n_dedup, n_trace_read, n_trace_write
        bucket = []
        while effects and effects[0].get("_ts", 0) <= hi:
            bucket.append(effects.pop(0))
        reads = []
        writes = []
        for st in bucket:
            st.pop("_ts", None)
            st["source"] = "trace"
            if st["kind"] == "read":
                reads.append(st)
            elif st["kind"] in ("write", "edit"):
                if st["path"] in dedup_paths:
                    n_dedup += 1
                    continue
                writes.append(st)
        # writes before reads: recorded content lands before read pressure
        for st in writes:
            out.append(st)
            n_trace_write += 1
        for st in reads:
            out.append(st)
            n_trace_read += 1

    # preamble effects (container bring-up, before the first tool call)
    first_ts = next(
        (s["_ts"] for s in session_steps if "_ts" in s), None
    )
    preamble_hi = first_ts if first_ts is not None else float("inf")
    drain(preamble_hi, set())
    if out:
        out.insert(0, {"kind": "marker", "phase": "setup"})

    out.append({"kind": "marker", "phase": "agent"})
    for step in session_steps:
        end = step.pop("_end", None)
        step.pop("_ts", None)
        # only the step's OWN write/edit dedups its bucket: the pi tools are
        # the authoritative record of their own effects, but a traced write
        # to a path the session touched steps earlier is a NEW modification
        dedup_paths = (
            {step["path"]} if step["kind"] in ("write", "edit") else set()
        )
        out.append(step)
        if end is not None:
            drain(end, dedup_paths)
    drain(float("inf"), set())

    # private converter annotations (_readonly etc.) never reach the artifact
    for step in out:
        for k in [k for k in step if k.startswith("_")]:
            del step[k]

    stats.update(
        {
            "n_marker": sum(1 for s in out if s["kind"] == "marker"),
            "n_trace_read": n_trace_read,
            "n_trace_write_edit": n_trace_write,
            "n_trace_dedup": n_dedup,
            "n_trace_exec_skipped": n_trace_exec,
            "n_trace_modify": trace_stats["n_modify"],
        }
    )
    stats["n_steps"] = len(out)
    return out, stats


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("session", help="pi session JSONL file")
    ap.add_argument("--trace", required=True, help="tracer harvest dir")
    ap.add_argument("--out", help="output file (default stdout)")
    ap.add_argument(
        "--drop-readonly",
        action="store_true",
        help="drop read/grep/find/ls session calls (pre-2026-09 behavior)",
    )
    args = ap.parse_args()

    steps, stats = merge(args.session, args.trace,
                         include_readonly=not args.drop_readonly)
    for step in steps:
        for k in [k for k in step if k.startswith("_")]:
            del step[k]
    text = "\n".join(json.dumps(s, ensure_ascii=False) for s in steps) + "\n"
    if args.out:
        Path(args.out).write_text(text, encoding="utf-8")
    else:
        sys.stdout.write(text)
    json.dump(stats, sys.stderr, indent=2)
    sys.stderr.write("\n")


if __name__ == "__main__":
    main()
