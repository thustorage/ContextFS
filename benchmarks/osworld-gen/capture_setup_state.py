#!/usr/bin/env python3
"""capture_setup_state — per-task post-setup FS state for the FC arm.

OSWorld task setups (TaskClass.setup / config setup) mutate the guest before
the agent runs: 023 installs ~/miniconda3 + clones ~/ROBOX, 018 plants
calendar.ics into evolution's store, ... The FC arm boots ONE static desktop
pack with no network, so that state must be captured once from the docker VM
(where the real setup runs) and shipped into the pack as per-task tarballs
(extracted by guest-init-desktop.sh at boot, keyed on astask=).

Per task: parse the frozen steps for referenced paths (read/write/edit.path,
exec.cwd), keep only paths MISSING from the pack tree (collapse to the
highest missing ancestor so ~/ROBOX/x.py captures the whole repo) plus a
small always-list of setup-rewritten dotfiles, boot docker, env.reset (the
real setup runs), tar the list in-guest, download to the out dir.

Usage:
  capture_setup_state.py 018 023 092          # these tasks
  capture_setup_state.py                      # every frozen task
"""
import json
import os
import sys
import tarfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
sys.path.insert(0, str(HERE))

import generate  # noqa: E402  (load_tasks, build_env_and_agent)
import trace_remote  # noqa: E402  (wait_ready)

PACK = Path("/mnt/disk/agentstate/rootfs/osworld-desktop")
OUT = Path("/mnt/disk/agentstate/setup-state")
FROZEN = HERE / "frozen"
SKIP_PREFIXES = ("/proc", "/sys", "/dev", "/run", "/mnt/agentvfs")
# setup rewrites these in place (conda init, shell rc) — same-name files in
# the pack have setup-less content, so always take the post-setup version
ALWAYS = ("/home/user/.bashrc", "/home/user/.profile", "/home/user/.condarc",
          "/home/user/.bash_profile")
GUEST_LIST = "/tmp/capture.list"
GUEST_TAR = "/tmp/setup-state.tar.gz"


def log(msg):
    print(f"[capture {time.strftime('%H:%M:%S')}] {msg}", flush=True)


def referenced_paths(task_id):
    paths = set()
    for line in (FROZEN / f"{task_id}.steps.jsonl").open():
        s = json.loads(line)
        kind = s.get("kind")
        p = None
        if kind in ("read", "write", "edit"):
            p = s.get("path")
        elif kind == "exec":
            p = s.get("cwd")
        if p and p.startswith("/") and \
                not p.startswith(SKIP_PREFIXES):
            paths.add(p)
    return paths


def capture_list(paths):
    """Referenced paths missing from the pack, collapsed to the highest
    missing ancestor (a cloned repo / conda install appears as one dir)."""
    missing = set()
    for p in sorted(paths):
        cur = Path(p)
        while not (PACK / str(cur).lstrip("/")).exists() and \
                str(cur) not in ("/", "."):
            # keep the path itself; ancestors handled by the collapse below
            missing.add(str(cur))
            cur = cur.parent
    collapsed = set()
    for p in sorted(missing):
        if not any(p.startswith(a + "/") for a in collapsed):
            collapsed.add(p)
    return sorted(collapsed | set(ALWAYS))


def _out(res):
    """trace_remote._run returns the server response dict."""
    return str((res or {}).get("output", ""))


def capture_task(cfg, repo, task_id, example):
    want = capture_list(referenced_paths(task_id))
    log(f"[{task_id}] {len(want)} capture paths "
        f"(e.g. {want[:3]}{'...' if len(want) > 3 else ''})")
    if not want:
        return None

    env, _agent = generate.build_env_and_agent(cfg, repo)
    try:
        log(f"[{task_id}] docker reset + real setup")
        env.reset(task_config=example)
        trace_remote.wait_ready(env.controller)
        ctrl = env.controller

        # the bash endpoint kills calls at 60s and the client retries 3x —
        # launch the tar detached + idempotent (pgrep guard), poll a done
        # sentinel, then download (start_driver lesson from the null arm)
        body = "\n".join(want) + "\n"
        # /tmp/tmp_file (023: 1.8G fallocate) is eval-only state, never
        # referenced by replay steps, and the guest disk is nearly full
        # after setup — drop it so the tar has somewhere to land
        # tar rc 1 = "some files vanished/changed while reading" — the
        # warnings are generation-time transients (tmp scripts, chromium
        # scratch) we do not need; accept rc<=1 when the archive exists
        packer = (
            f"#!/bin/sh\nrm -f /tmp/tmp_file\ntar --sparse"
            f" --ignore-failed-read -czf {GUEST_TAR}"
            f" -C / -T {GUEST_LIST} 2>/tmp/spack.err; r=$?;"
            f" [ $r -le 1 ] && [ -s {GUEST_TAR} ] && r=0;"
            f" echo $r > /tmp/spack.rc; touch /tmp/setup-state.done\n")
        script = (
            f"printf '%s' '{_b64(body)}' | base64 -d > {GUEST_LIST}; "
            f"printf '%s' '{_b64(packer)}' | base64 -d > /tmp/spack.sh; "
            "chmod +x /tmp/spack.sh; "
            "pgrep -f '[s]pack.sh' >/dev/null && echo RUNNING && exit 0; "
            "rm -f /tmp/setup-state.done; "
            "setsid nohup /tmp/spack.sh >/dev/null 2>&1 & echo LAUNCHED")
        log(f"[{task_id}] guest tar launched: "
            f"{_out(trace_remote._run(ctrl, script)).strip()}")
        deadline = time.time() + 1800
        while time.time() < deadline:
            time.sleep(5)
            out = _out(trace_remote._run(
                ctrl,
                # rc 0 either way — _run raises on rc!=0, and "still
                # packing" is a normal poll outcome, not a failure
                "test -f /tmp/setup-state.done && echo DONE || echo WAIT",
                timeout=30))
            if "DONE" in out:
                break
        else:
            raise RuntimeError("guest tar never finished")
        tar_rc = _out(trace_remote._run(ctrl, "cat /tmp/spack.rc", timeout=30))
        tar_err = _out(trace_remote._run(ctrl, "tail -5 /tmp/spack.err",
                                         timeout=30))
        log(f"[{task_id}] guest tar rc={tar_rc.strip()} {tar_err.strip()}")
        if tar_rc.strip() != "0":
            raise RuntimeError(f"guest tar rc={tar_rc.strip()}: {tar_err}")
        out = _out(trace_remote._run(ctrl, f"ls -la {GUEST_TAR}", timeout=30))
        log(f"[{task_id}] guest tar: {out.strip()}")
        want_size = int(_out(trace_remote._run(
            ctrl, f"stat -c %s {GUEST_TAR}", timeout=30)).strip())
        data = None
        for attempt in range(3):
            data = ctrl.get_file(GUEST_TAR)
            if data and len(data) == want_size:
                break
            log(f"[{task_id}] download {len(data) if data else 0}"
                f"/{want_size} — retry {attempt + 1}")
        if not data or len(data) != want_size:
            raise RuntimeError(
                f"download truncated: {len(data) if data else 0}"
                f"/{want_size} after 3 tries")
        dest = OUT / f"{task_id}.tar.gz"
        dest.write_bytes(data)
        # sanity: the tar must list at least one member
        with tarfile.open(dest) as tf:
            n = sum(1 for _ in tf)
        log(f"[{task_id}] -> {dest} ({len(data) / 1e6:.1f} MB, {n} members)")
        return dest
    finally:
        env.close()


def _b64(text):
    import base64
    return base64.b64encode(text.encode()).decode()


def main():
    cfg = json.loads((HERE / "gen-config.json").read_text())
    for k, v in (cfg.get("extra_env") or {}).items():
        os.environ[k] = v
    repo = Path(cfg.get("osworld_repo", "../OSWorld-V2"))
    if not repo.is_absolute():
        repo = (HERE / repo).resolve()
    os.chdir(str(repo))  # docker provider paths are CWD-relative upstream

    wanted = set(sys.argv[1:])
    tasks = [(d, t, ex) for d, t, ex in generate.load_tasks(cfg, repo)
             if (FROZEN / f"{t}.steps.jsonl").exists()
             and (not wanted or t in wanted)]
    if not tasks:
        raise SystemExit("no matching frozen tasks")
    OUT.mkdir(parents=True, exist_ok=True)

    failures = []
    for _domain, task_id, example in tasks:
        try:
            capture_task(cfg, repo, task_id, example)
        except Exception as e:
            log(f"[{task_id}] FAILED: {e}")
            failures.append(task_id)
    if failures:
        raise SystemExit(f"capture failed for: {', '.join(failures)}")


if __name__ == "__main__":
    main()
