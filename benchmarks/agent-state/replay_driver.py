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
import select
import subprocess
import sys
import time
from pathlib import Path


class Driver:
    def __init__(self, steps, workspace, run_dir, think_cap, exec_env,
                 transport="file"):
        self.steps = steps
        self.pc = 0
        self.workspace = workspace
        self.run_dir = Path(run_dir)
        self.think_cap = think_cap
        self.exec_env = exec_env
        self.transport = transport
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
        if self.transport == "serial":
            return self._wait_go_serial(verb, extra, seq)
        return self._wait_go_file(verb, extra, seq)

    def _wait_go_file(self, verb, extra, seq):
        at = self.run_dir / f"atverb-{seq}.json"
        at.write_text(json.dumps({"seq": seq, "verb": verb, **extra,
                                  "pc": self.pc, "ts": time.time()}))
        go = self.run_dir / f"go-{seq}.json"
        t0 = time.time()
        while not go.exists():
            if time.time() - t0 > 900:
                raise TimeoutError(f"go seq={seq} ({verb}) timed out")
            time.sleep(0.05)
        return json.loads(go.read_text())

    def _wait_go_serial(self, verb, extra, seq):
        """Guest-side protocol: ATVERB out on the serial console, GO lines
        back from the host FIFO ("GO <seq> [resume_step|-]")."""
        payload = {"seq": seq, "verb": verb, **extra, "pc": self.pc}
        print(f"ATVERB {seq} {verb} {json.dumps(payload)}", flush=True)
        t0 = time.time()
        buf = ""
        while True:
            r, _, _ = select.select([sys.stdin], [], [], 0.5)
            if time.time() - t0 > 900:
                raise TimeoutError(f"go seq={seq} ({verb}) timed out")
            if not r:
                continue
            chunk = os.read(sys.stdin.fileno(), 4096)
            if not chunk:
                continue
            buf += chunk.decode(errors="replace")
            while "\n" in buf:
                line, buf = buf.split("\n", 1)
                parts = line.strip().split()
                if len(parts) >= 2 and parts[0] == "GO" and parts[1] == str(seq):
                    res = {"ok": True}
                    if len(parts) >= 3 and parts[2] != "-":
                        res["resume_step"] = int(parts[2])
                    if len(parts) >= 4 and parts[3].startswith("fork:"):
                        res["fork_len"] = int(parts[3].split(":")[1])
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
        os.fsync(fd)  # durable bytes before the checkpoint boundary (Tier 2)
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
        if not fresh_ok:
            # Gate-5 envelope: within the attr/data window a fresh read can
            # observe content behind the old size; it converges at expiry
            time.sleep(1.2)
            fresh = Path(s["file"]).read_bytes()
            fresh_ok = fresh == content
        print(f"probe atomicity-verify {s['file']}: held={held_state} fresh_ok={fresh_ok}",
              file=sys.stderr)
        if not fresh_ok:
            # diagnostic: show what each side actually sees
            print(f"probe expect[:32]={content[:32].hex()}", file=sys.stderr)
            print(f"probe fresh[:32]={fresh[:32].hex()}", file=sys.stderr)
        try:
            os.close(fd)
        except OSError as e:
            # a flush failure at close on an fsync'd file is a recorded
            # narrowing (vendored-daemon anomaly), not a pairing violation
            held_state = f"close-fail:{e.errno}"
            print(f"probe close failed: {e}", file=sys.stderr)
        del self.probe_fds[s["file"]]
        if held_state == "MISMATCH" or not fresh_ok:
            return 2
        if held_state.startswith(("clean-fail", "close-fail")):
            return 5
        return 0

    def _fork_children(self, res, fork_pc):
        """CRIU-baseline fork: self-fork N children, each on its own fs
        view (bind-mounted at /testbed in a private mount namespace),
        replaying fork_len steps then exiting. go payload:
        {"fork_children": N, "fork_len": L, "child_views": [path, ...]}"""
        n = res["fork_children"]
        views = res.get("child_views", [])
        self.fork_tag = res.get("fork_label", "")
        for idx in range(n):
            pid = os.fork()
            if pid == 0:
                try:
                    self._child_main(idx + 1, views[idx] if idx < len(views) else None,
                                     res.get("fork_len", 12), fork_pc)
                finally:
                    os._exit(0)

    def _child_main(self, idx, view, fork_len, fork_pc):
        import ctypes
        if view:
            libc = ctypes.CDLL(None, use_errno=True)
            if libc.unshare(0x00020000) != 0:  # CLONE_NEWNS
                print(f"child {idx}: unshare failed errno={ctypes.get_errno()}",
                      file=sys.stderr)
            else:
                subprocess.run(["mount", "--bind", view, "/testbed"], check=False)
        done = 0
        pc = fork_pc + 1
        while done < fork_len and pc < len(self.steps):
            s = self.steps[pc]
            kind = s["kind"]
            rc = 0
            if kind == "exec":
                rc = self.step_exec(s)
            elif kind == "write":
                rc = self.step_write(s)
            elif kind == "edit":
                rc = self.step_edit(s)
            self.log(pc, kind, f"child{idx}:{s.get('command', s.get('path', ''))[:60]}",
                     time.time(), 0.0, rc)
            done += 1
            pc += 1
        tag = getattr(self, "fork_tag", "")
        stem = f"child-{tag}-{idx}" if tag else f"child-{idx}"
        with open(self.run_dir / f"{stem}-log.csv", "w", newline="") as f:
            w = csv.writer(f)
            w.writerow(["idx", "kind", "detail", "started", "dur_s", "rc"])
            w.writerows(self.log_rows)
        # per-child workspace hash: proves every child started from the same base
        h = hashlib.sha256()
        for p in sorted(Path("/testbed").rglob("agentstate-probe.bin")):
            h.update(p.read_bytes())
        (self.run_dir / f"{stem}.json").write_text(json.dumps(
            {"idx": idx, "view": view, "steps": done, "probe_sha": h.hexdigest()}))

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
                # fork handling FIRST: both a parent self-forking children
                # and an FC child resuming in fork-mode must apply before
                # the resume jump's continue skips them
                if verb == "fork" and res.get("fork_children"):
                    self._fork_children(res, i)
                elif res.get("fork_len"):
                    self.fork_remaining = res["fork_len"]
                    print(f"driver fork-mode: replay {self.fork_remaining} steps",
                          file=sys.stderr)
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
            if getattr(self, "fork_remaining", None) is not None:
                self.fork_remaining -= 1
                if self.fork_remaining <= 0:
                    print("CHILD_DONE", file=sys.stderr)
                    return 0
        return 0


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("steps")
    ap.add_argument("--workspace", default="/testbed")
    ap.add_argument("--run-dir", required=True)
    ap.add_argument("--think-cap", type=float, default=0.0,
                    help="cap think sleeps (0 = replay without LLM latency)")
    ap.add_argument("--transport", choices=["file", "serial"], default="file",
                    help="file = atverb/go mailbox in run-dir; serial = "
                         "ATVERB/GO lines over the console (in-guest)")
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

    driver = Driver(steps, args.workspace, run_dir, args.think_cap, env,
                    transport=args.transport)
    rc = driver.run()

    with open(run_dir / "steps-log.csv", "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(["idx", "kind", "detail", "started", "dur_s", "rc"])
        w.writerows(driver.log_rows)
    print(f"driver done: {len(steps)} steps, rc={rc}")
    return rc


if __name__ == "__main__":
    sys.exit(main())
