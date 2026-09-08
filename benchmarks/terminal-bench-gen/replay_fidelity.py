#!/usr/bin/env python3
"""replay_fidelity: align generation-time tool errors with null-arm replay rcs.

replay_check.py's report counts nonzero-rc steps, but a trajectory faithfully
replaying an agent's own failing iteration (buggy script, then fixed) also
shows rc!=0. This pass separates that class from real environment divergence
by pairing each replayed exec/write/edit step with its generation-time pi
toolResult.isError flag (walk logic mirrors pi_session_to_replay.py's
active-branch walk and malformed-call drop):

  orig ok  + replay rc=0   -> faithful
  orig err + replay rc!=0  -> faithful-failure (agent's own iteration)
  orig ok  + replay rc!=0  -> DIVERGED (offline-replay gap, mirror candidate)
  orig err + replay rc=0   -> diverged-benign (transient online failure)

Usage: replay_fidelity.py --task data-anonymization | --all
Reads: frozen/<task>.steps.jsonl, jobs/<job>/<task>__*/agent/pi/sessions/*.jsonl,
and the newest /mnt/disk/tmp/tbgen/replay/<task>-*/run/steps-log.csv.
Stdlib only.
"""
import argparse
import json
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
FROZEN = HERE / "frozen"
JOBS = Path("/mnt/disk/tmp/tbgen/jobs")
REPLAY_ROOT = Path("/mnt/disk/tmp/tbgen/replay")

sys.path.insert(0, str(HERE.parent / "trajectory-gen"))
import pi_session_to_replay as conv  # noqa: E402  (load_branch, to_step)


def orig_error_flags(session_path):
    """Per emitted mutating step, in order: (kind, orig_isError)."""
    _header, branch = conv.load_branch(session_path)
    results = {}  # toolCallId -> isError
    for entry in branch:
        if entry.get("type") != "message":
            continue
        msg = entry["message"]
        if msg.get("role") == "toolResult":
            results[msg.get("toolCallId")] = bool(msg.get("isError"))
    pairs = []
    for entry in branch:
        if entry.get("type") != "message":
            continue
        msg = entry["message"]
        if msg.get("role") != "assistant" or msg.get("timestamp") is None:
            continue
        for call in msg.get("content", []):
            if not (isinstance(call, dict) and call.get("type") == "toolCall"):
                continue
            if call.get("name") not in conv.MUTATING_TOOLS:
                continue
            step = conv.to_step(call["name"], call.get("arguments", {}))
            if step is None:
                continue  # malformed: dropped by the converter, no step emitted
            pairs.append((step["kind"], results.get(call.get("id"))))
    return pairs


def replay_rows(task):
    runs = sorted(REPLAY_ROOT.glob(f"{task}-*/run/steps-log.csv"))
    if not runs:
        return None
    rows = []
    for line in runs[-1].read_text().splitlines()[1:]:
        r = line.split(",")
        if r[3] in ("exec", "write", "edit"):
            rows.append({"idx": r[0], "kind": r[3], "rc": r[-1],
                         "detail": r[4][:100]})
    return rows


def fidelity(task, job):
    sessions = sorted(JOBS.glob(f"{job}/{task}__*/agent/pi/sessions/*.jsonl"))
    if not sessions:
        return {"task": task, "error": "no session"}
    rows = replay_rows(task)
    if rows is None:
        return {"task": task, "error": "no replay steps-log (run replay_check first)"}
    pairs = orig_error_flags(sessions[-1])
    if len(pairs) != len(rows):
        return {"task": task, "error":
                f"alignment mismatch: {len(pairs)} orig steps vs {len(rows)} replayed"}
    out = {"task": task, "faithful": 0, "faithful_failure": 0,
           "diverged": [], "diverged_benign": 0, "unknown_orig": 0}
    for (kind, orig_err), row in zip(pairs, rows):
        if kind != row["kind"]:
            return {"task": task, "error":
                    f"kind mismatch at idx {row['idx']}: orig {kind} vs replay {row['kind']}"}
        rc0 = row["rc"] == "0"
        if orig_err is None:
            out["unknown_orig"] += 1
        elif not orig_err and rc0:
            out["faithful"] += 1
        elif orig_err and not rc0:
            out["faithful_failure"] += 1
        elif not orig_err and not rc0:
            out["diverged"].append(row)
        else:
            out["diverged_benign"] += 1
    out["diverged_net"] = sum(
        any(h in r["detail"] for h in
            ("pip ", "pip3 ", "apt", "curl", "wget", "git clone", "npm ",
             "uv pip", "conda install", "cargo ", "go get", "huggingface"))
        for r in out["diverged"])
    return out


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--task")
    ap.add_argument("--all", action="store_true")
    ap.add_argument("--job", default="tb40-full")
    args = ap.parse_args()
    if not args.all and not args.task:
        ap.error("--task or --all required")
    tasks = ([args.task] if args.task
             else sorted(p.name[:-len(".steps.jsonl")]
                         for p in FROZEN.glob("*.steps.jsonl")))
    results = []
    for t in tasks:
        r = fidelity(t, args.job)
        results.append(r)
        if "error" in r:
            print(f"{t:40s} {r['error']}")
        else:
            print(f"{t:40s} faithful={r['faithful']:4d} "
                  f"own-fail={r['faithful_failure']:3d} "
                  f"DIVERGED={len(r['diverged']):3d} (net {r['diverged_net']}) "
                  f"benign={r['diverged_benign']}")
    out = REPLAY_ROOT / f"fidelity-{args.job}.json"
    out.write_text(json.dumps(results, indent=2) + "\n")
    ok = [r for r in results if "error" not in r]
    div = sum(len(r["diverged"]) for r in ok)
    print(f"\n{len(ok)}/{len(results)} aligned; {div} total diverged steps "
          f"-> {out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
