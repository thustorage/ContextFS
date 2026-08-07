#!/usr/bin/env python3
"""agent-state replay driver — executes an annotated trajectory in-sandbox.

Runs inside the instance env (container or guest) and replays the frozen
steps deterministically:

  think  — sleep(seconds, capped by --think-cap; 0 keeps wall time low)
  exec   — bash -c command, cwd = workspace, PATH prepends the conda
           testbed env; offline: PIP_NO_INDEX/PIP_FIND_LINKS point pip at
           the mounted mirror
  write  — write file (pi write-tool semantics)
  edit   — unique oldText->newText replacement (pi edit-tool semantics)
  verb   — checkpoint/fork/rollback: post run/atverb-<seq>.json and wait
           for run/go-<seq>.json from the harness (quiescent point: no
           step in flight). rollback carries resume_step: the driver
           rewinds its pc and replays from there.
  probe  — atomicity-write: create file with deterministic bytes and hold
           the fd open; atomicity-verify: after a restore, read through
           the held fd and a fresh open, compare (A1 shape, Gate 6 style)

Per-step log to run/steps-log.csv: idx,kind,detail,started,dur_s,rc
"""
import argparse
import csv
import hashlib
import json
import os
import subprocess
import sys
import time
from pathlib import Path


class Driver:
    def __init__(self, steps, workspace, run_dir, think_cap, exec_env):
        self.steps = steps
        self.pc = 0
        self.workspace = workspace
        self.run_dir = Path(run_dir)
        self.think_cap = think_cap
        self.exec_env = exec_env
        self.log_rows = []
        self.verb_seq = 0
        self.probe_fds = {}
        self.probe_expect = {}

    def log(self, idx, kind, detail, started, dur, rc):
        self.log_rows.append(
            [idx, kind, detail.replace("\n", "\\n")[:200],
             f"{started:.3f}", f"{dur:.3f}", rc]
        )

    def wait_go(self, verb, extra):
        self.verb_seq += 1
        seq = self.verb_seq
        at = self.run_dir / f"atverb-{seq}.json"
        at.write_text(json.dumps({"seq": seq, "verb": verb, **extra,
                                  "pc": self.pc, "ts": time.time()}))
        go = self.run_dir / f"go-{seq}.json"
        t0 = time.time()
        while not go.exists():
            if time.time() - t0 > 900:
                raise TimeoutError(f"go seq={seq} ({verb}) timed out")
            time.sleep(0.05)
        res = json.loads(go.read_text())
        return res

    def step_think(self, s):
        time.sleep(min(s["seconds"], self.think_cap))
        return 0

    def step_exec(self, s):
        r = subprocess.run(
            ["bash", "-c", s["command"]],
            cwd=self.workspace,
            env=self.exec_env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        return r.returncode

    def step_write(self, s):
        p = Path(s["path"])
        if not p.is_absolute():
            p = Path(self.workspace) / p
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(s["content"])
        return 0

    def step_edit(self, s):
        p = Path(s["path"])
        if not p.is_absolute():
            p = Path(self.workspace) / p
        text = p.read_text()
        for e in s["edits"]:
            old, new = e["oldText"], e["newText"]
            n = text.count(old)
            if n != 1:
                print(f"edit: oldText x{n} in {p} (want exactly 1)",
                      file=sys.stderr)
                return 1
            text = text.replace(old, new, 1)
        p.write_text(text)
        return 0

    def probe_atomicity_write(self, s):
        unit = hashlib.sha256(s.get("tag", "probe").encode()).hexdigest().encode() + b"\n"
        content = (unit * (s["bytes"] // len(unit) + 1))[: s["bytes"]]
        p = Path(s["file"])
        p.parent.mkdir(parents=True, exist_ok=True)
        fd = os.open(p, os.O_CREAT | os.O_RDWR | os.O_TRUNC, 0o644)
        os.write(fd, content)
        self.probe_fds[s["file"]] = fd  # held open across the checkpoint
        self.probe_expect[s["file"]] = content
        return 0

    def probe_atomicity_verify(self, s):
        content = self.probe_expect[s["file"]]
        fd = self.probe_fds[s["file"]]
        os.lseek(fd, 0, os.SEEK_SET)
        # A fs-layer switch (branch create/abort) may invalidate the held
        # fd — a clean failure (EIO/ENOENT/ESTALE) is a recorded narrowing,
        # not a pairing violation; a wrong-bytes read is.
        try:
            held = os.read(fd, len(content) + 1)
            held_state = "ok" if held == content else "MISMATCH"
        except OSError as e:
            held_state = f"clean-fail:{e.errno}"
        fresh = Path(s["file"]).read_bytes()
        fresh_ok = fresh == content
        print(f"probe atomicity-verify {s['file']}: held={held_state} fresh_ok={fresh_ok}",
              file=sys.stderr)
        os.close(fd)
        del self.probe_fds[s["file"]]
        if held_state == "MISMATCH" or not fresh_ok:
            return 2
        return 5 if held_state.startswith("clean-fail") else 0

    def run(self):
        while self.pc < len(self.steps):
            i = self.pc
            s = self.steps[i]
            kind = s["kind"]
            t0 = time.time()
            rc = 0
            detail = ""
            if kind == "think":
                rc = self.step_think(s)
                detail = f"{s['seconds']}s"
            elif kind == "exec":
                rc = self.step_exec(s)
                detail = s["command"][:80]
            elif kind == "write":
                rc = self.step_write(s)
                detail = s["path"]
            elif kind == "edit":
                rc = self.step_edit(s)
                detail = s["path"]
            elif kind == "verb":
                verb = s["verb"]
                extra = {k: v for k, v in s.items() if k not in ("kind", "verb")}
                res = self.wait_go(verb, extra)
                detail = f"{verb} {s.get('label', '')}"
                rc = 0 if res.get("ok", True) else 3
                # A rollback handler may redirect the pc (CRIU-restored
                # drivers land back at the checkpoint's pc; the annotation
                # names where replay continues)
                resume = res.get("resume_step") or (
                    s["resume_step"] if verb == "rollback" and "resume_step" in s
                    else None)
                if resume is not None:
                    self.pc = resume
                    self.log(i, kind, detail, t0, time.time() - t0, rc)
                    continue
            elif kind == "probe":
                if s["name"] == "atomicity-write":
                    rc = self.probe_atomicity_write(s)
                elif s["name"] == "atomicity-verify":
                    rc = self.probe_atomicity_verify(s)
                detail = s["name"]
            else:
                rc = 4
            self.log(i, kind, detail, t0, time.time() - t0, rc)
            self.pc += 1
        return 0


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("steps")
    ap.add_argument("--workspace", default="/testbed")
    ap.add_argument("--run-dir", required=True)
    ap.add_argument("--think-cap", type=float, default=0.0,
                    help="cap think sleeps (0 = replay without LLM latency)")
    args = ap.parse_args()

    steps = [json.loads(l) for l in Path(args.steps).read_text().splitlines()
             if l.strip()]
    run_dir = Path(args.run_dir)
    run_dir.mkdir(parents=True, exist_ok=True)

    env = dict(os.environ)
    conda_env = os.environ.get("AGENTSTATE_CONDA_ENV") or "/opt/miniconda3/envs/testbed/bin"
    env["PATH"] = conda_env + ":" + env.get("PATH", "")
    # replay is network-off: pip/apt resolve from the mounted mirror only
    mirror = os.environ.get("AGENTSTATE_MIRROR", "/mirror")
    env["PIP_NO_INDEX"] = "1"
    env["PIP_FIND_LINKS"] = f"{mirror}/wheels/py3 {mirror}/wheels/py36"
    env["HF_DATASETS_OFFLINE"] = "1"
    env["HF_DATASETS_CACHE"] = f"{mirror}/hf/datasets"

    driver = Driver(steps, args.workspace, run_dir, args.think_cap, env)
    rc = driver.run()

    with open(run_dir / "steps-log.csv", "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(["idx", "kind", "detail", "started", "dur_s", "rc"])
        w.writerows(driver.log_rows)
    print(f"driver done: {len(steps)} steps, rc={rc}")
    return rc


if __name__ == "__main__":
    sys.exit(main())
