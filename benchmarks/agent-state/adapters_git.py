# SPDX-License-Identifier: Apache-2.0
"""git worktree + CRIU baseline adapter (process-level, no template pool).

The "compose stock tools" baseline: fs state via git commits on the
/testbed repo, process state via stock CRIU 4.1.1 dumps of the replay
driver. Runs inside agentstate-criu:questing with the canonical rootfs
bind-mounted; replay is network-off against the mirror.

  checkpoint k: driver quiescent (atverb) → criu dump onto tmpfs
                (incremental chain, --leave-running) + git add -A /
                git commit → label = sha. Both walls measured separately —
                this baseline has no async masking (that is DeltaCR's
                differentiator), the pairing glue is built here and its
                cost is the finding (A1).
  rollback k:   SIGKILL driver → git reset --hard sha + git clean -fdx →
                criu restore (eager; deltabox-sim D8 convention) → the
                restored driver is parked at checkpoint k's go-wait →
                go-<seq_k> posted → it replays from there (memory and fs
                both at the checkpoint instant — the A1 pairing).
  fork N:       v1 stamps cannot-express (pid/mount-namespace child work
                is the follow-up; git worktree children alone do not
                inherit memory).

Store/RSS deltas: dump-dir bytes, .git bytes after commit, driver RSS.
"""
import json
import os
import shutil
import subprocess
import time
from pathlib import Path

CRIU_IMAGE = "agentstate-criu:questing"


def sh(cmd, check=True, **kw):
    return subprocess.run(cmd, check=check, **kw)


def sh_out(cmd, **kw):
    kw.setdefault("check", True)
    return subprocess.run(cmd, capture_output=True, text=True, **kw).stdout.strip()


def image_name(iid, arch="x86_64"):
    return f"swebench/sweb.eval.{arch}.{iid.lower().replace('__', '_1776_')}:latest"


class GitCriuAdapter:
    name = "git-criu"

    def __init__(self, cfg):
        self.cfg = cfg
        self.iid = cfg["instance"]
        self.run_dir = cfg["run_dir"]
        self.cname = f"agentstate-git-{os.getpid()}"
        self.ckpt_seq = {}
        self.ckpt_sha = {}
        self.detail = []

    # ---------------------------------------------------------- helpers
    def dexec(self, argv, check=True, **kw):
        return sh(["docker", "exec", self.cname] + argv, check=check, **kw)

    def dexec_out(self, argv, **kw):
        return sh_out(["docker", "exec", self.cname] + argv, **kw)

    def driver_pid(self):
        return int((self.run_dir / "run" / "driver.pid").read_text().strip())

    def git(self, *args, wall=False):
        t0 = time.perf_counter()
        self.dexec(["git", "-C", "/testbed", "-c", "user.email=a@b",
                    "-c", "user.name=traj"] + list(args))
        return (time.perf_counter() - t0) * 1e6 if wall else None

    def dir_bytes(self, path):
        return int(self.dexec_out(["du", "-sb", path]).split()[0])

    # ---------------------------------------------------------- harness API
    def prepare(self):
        iid = self.iid
        root = Path("/mnt/disk/agentstate/rootfs") / iid
        if not root.exists():
            raise RuntimeError(f"canonical rootfs missing: {root} (run rootfs export)")
        cell = Path("/mnt/disk/agentstate/cells") / f"{iid}.{os.getpid()}"
        if cell.exists():
            shutil.rmtree(cell)
        shutil.copytree(root, cell, symlinks=True)
        self.cell = cell
        envs = self.dexec_env_name(cell)
        self.env_path = f"/opt/miniconda3/envs/{envs}/bin"
        sh([
            "docker", "run", "-d", "--name", self.cname,
            "--init",                                 # tini as PID 1: reaps
            # zombies — a killed driver must not pin pids for criu restore
            "--privileged", "--network", "none",
            "--tmpfs", "/criu-images:rw,exec,size=2g",
            "-v", f"{cell}/testbed:/testbed",
            "-v", f"{cell}/opt/miniconda3:/opt/miniconda3",
            "-v", f"{Path(self.cfg['mirror'])}:/mirror:ro",
            "-v", f"{self.run_dir}:/work",
            "--entrypoint", "sleep",
            CRIU_IMAGE, "infinity",
        ])
        sh(["docker", "cp", str(self.cfg["driver"]), f"{self.cname}:/work/replay_driver.py"])
        # /testbed is bind-mounted from a host uid dir; container root needs this
        self.dexec(["git", "config", "--global", "--add", "safe.directory", "/testbed"])

    @staticmethod
    def dexec_env_name(cell):
        envs = cell / "opt" / "miniconda3" / "envs"
        if not envs.exists():
            return None
        names = [p.name for p in envs.iterdir() if p.is_dir()]
        return "testbed" if "testbed" in names else (names[0] if names else None)

    def start_driver(self):
        env_prefix = f"export PATH={self.env_path}:$PATH && " if self.env_path else ""
        sh([
            "docker", "exec", "-d", "-e", "AGENTSTATE_MIRROR=/mirror",
            "-e", f"AGENTSTATE_CONDA_ENV={self.env_path or ''}",
            self.cname, "sh", "-c",
            env_prefix + "cd /testbed && "
            "python3 /work/replay_driver.py /work/annotated.jsonl "
            "--workspace /testbed --run-dir /work/run "
            f"--think-cap {self.cfg['think_cap']} "
            "> /work/run/driver.log 2>&1 & echo $! > /work/run/driver.pid",
        ])

    def at_verb(self, verb, extra):
        if verb == "checkpoint":
            return self._checkpoint(extra["label"], extra["seq"])
        if verb == "rollback":
            return self._rollback(extra["label"], extra)
        if verb == "fork":
            return self._fork(extra)
        return {"verb": verb, "latency_us": 0, "status": "failed",
                "note": f"unknown verb {verb}"}

    def wait_done(self):
        """Driver gone is only fatal if it stays gone — a rollback
        intentionally kills the driver for the restore window."""
        t0 = time.time()
        gone_since = None
        while not (self.run_dir / "run" / "steps-log.csv").exists():
            if time.time() - t0 > 3600:
                raise TimeoutError("driver never finished")
            r = subprocess.run(
                ["docker", "exec", self.cname, "pgrep", "-f", "replay_driver.py"],
                capture_output=True)
            if r.returncode != 0:
                if gone_since is None:
                    gone_since = time.time()
                elif time.time() - gone_since > 120:
                    log = self.run_dir / "run" / "driver.log"
                    tail = log.read_text()[-2000:] if log.exists() else "(no driver.log)"
                    raise RuntimeError(f"driver died mid-run:\n{tail}")
            else:
                gone_since = None
            time.sleep(2)

    def teardown(self):
        self.dexec(["chown", "-R", f"{os.getuid()}:{os.getgid()}", "/work"],
                   check=False)
        sh(["docker", "rm", "-f", self.cname], check=False, capture_output=True)
        if getattr(self, "cell", None) and self.cell.exists():
            shutil.rmtree(self.cell, ignore_errors=True)

    # ---------------------------------------------------------- verbs
    def _checkpoint(self, label, seq):
        pid = self.driver_pid()
        t0 = time.perf_counter()
        self.dexec(["bash", "-c",
                    f"rm -rf /criu-images/{label} && mkdir -p /criu-images/{label}"])
        dump_rc = self.dexec([
            "criu", "dump", "-t", str(pid), "-D", f"/criu-images/{label}",
            "--track-mem", "--leave-running", "--shell-job",
            "-o", "dump.log"], check=False).returncode
        t_dump = (time.perf_counter() - t0) * 1e6
        t1 = time.perf_counter()
        self.git("add", "-A")
        self.git("commit", "-q", "-m", label, "--allow-empty")
        sha = self.git_rev()
        t_fs = (time.perf_counter() - t1) * 1e6
        self.ckpt_seq[label] = seq
        self.ckpt_sha[label] = sha
        self.last_ckpt = label
        # criu validates open-fd backing-file sizes at restore; the driver
        # appends to its log between dump and restore, so restore expects
        # the dump-time size. Record it; _rollback truncates back.
        log = self.run_dir / "run" / "driver.log"
        self.ckpt_log_size = getattr(self, "ckpt_log_size", {})
        self.ckpt_log_size[label] = log.stat().st_size if log.exists() else 0
        m = {
            "verb": "checkpoint", "label": label,
            "latency_us": int(t_dump + t_fs),
            "dump_us": int(t_dump), "fs_us": int(t_fs),
            "status": "ok" if dump_rc == 0 else "failed",
            "store_bytes_delta": self.dir_bytes(f"/criu-images/{label}")
            + self.dir_bytes("/testbed/.git"),
        }
        self.detail.append(m)
        return m

    def git_rev(self):
        return self.dexec_out(["git", "-C", "/testbed", "rev-parse", "HEAD"])

    def _rollback(self, label, extra):
        sha = self.ckpt_sha[label]
        seq_k = self.ckpt_seq[label]
        t0 = time.perf_counter()
        self.dexec(["pkill", "-9", "-f", "replay_driver.py"], check=False)
        time.sleep(0.5)
        self.git("reset", "--hard", "-q", sha)
        self.git("clean", "-fdxq")
        # criu refuses to restore an fd whose backing file changed size:
        # archive the log and truncate it back to its dump-time size.
        # The file is root-owned by the container driver — operate in-container.
        self.dexec(["sh", "-c",
                    f"cp /work/run/driver.log /work/run/driver-archived-{label}.log 2>/dev/null; "
                    f"truncate -s {self.ckpt_log_size.get(label, 0)} /work/run/driver.log"],
                   check=False)
        t_fs = (time.perf_counter() - t0) * 1e6
        self.dexec(["mkdir", "-p", f"/criu-images/{label}/.restore"])
        sh([
            "docker", "exec", "-d", self.cname,
            "criu", "restore", "-D", f"/criu-images/{label}",
            "--shell-job", "--work-dir", f"/criu-images/{label}/.restore",
            "-o", "restore.log",
        ], check=False)
        # restored driver is parked at checkpoint k's go-wait; clear stale
        # go files for seq >= k so it (and later checkpoints) wait for the
        # fresh responses written below / by the watcher
        for go in (self.run_dir / "run").glob("go-*.json"):
            try:
                if int(go.stem.split("-")[1]) >= seq_k:
                    go.unlink()
            except (ValueError, IndexError):
                continue
        t1 = time.perf_counter()
        deadline = t1 + 60
        while time.perf_counter() < deadline:
            r = subprocess.run(
                ["docker", "exec", self.cname, "pgrep", "-f", "replay_driver.py"],
                capture_output=True)
            if r.returncode == 0:
                break
            time.sleep(0.5)
        # persist the restore log for forensics either way (docker cp can't
        # read tmpfs mounts — copy inside the container to the bind mount)
        self.dexec(["sh", "-c",
                    f"cp /criu-images/{label}/.restore/restore.log "
                    f"/work/run/restore-{label}.log 2>/dev/null || true"],
                   check=False)
        if r.returncode != 0:
            log = self.dexec_out(["tail", "-20",
                                  f"/criu-images/{label}/.restore/restore.log"],
                                 check=False)
            return {"verb": "rollback", "label": label, "latency_us": 0,
                    "status": "failed", "note": f"restore failed: {log[-300:]}"}
        go = self.run_dir / "run" / f"go-{seq_k}.json"
        go.write_text(json.dumps({"ok": True, "resume_step": extra.get("resume_step")}))
        t_restore = (time.perf_counter() - t0) * 1e6
        rss = self.driver_rss()
        m = {
            "verb": "rollback", "label": label,
            "latency_us": int(t_restore),
            "fs_us": int(t_fs),
            "status": "ok", "rss_bytes_delta": rss,
            "store_bytes_delta": 0,
        }
        self.detail.append(m)
        return m

    def driver_rss(self):
        try:
            return int(self.dexec_out([
                "bash", "-c",
                "awk '/VmRSS/{print $2}' /proc/$(pgrep -f replay_driver.py)/status"],
                check=False)) * 1024
        except (ValueError, subprocess.CalledProcessError):
            return 0

    # ---------------------------------------------------------- fork
    def _fork(self, extra):
        """Driver self-forks N children, each on a git worktree of the
        last checkpoint (bind-mounted at /testbed in a private mount ns).
        Children replay fork_len steps and drop child-<i>.json markers;
        the parent continues main concurrently."""
        label = extra["label"]
        n = extra["n"]
        sha = self.ckpt_sha[self.last_ckpt]
        suffix = self.run_dir / f"fork-{label}-suffix.jsonl"
        fork_len = (len(suffix.read_text().splitlines()) if suffix.exists()
                    else 12)
        t0 = time.perf_counter()
        self.dexec(["mkdir", "-p", "/wts"])
        views = []
        for i in range(1, n + 1):
            wt = f"/wts/{label}-c{i}"
            self.dexec(["git", "-C", "/testbed", "-c", "user.email=a@b",
                        "-c", "user.name=traj",
                        "worktree", "add", "--detach", wt, sha])
            views.append(wt)
        t_setup = (time.perf_counter() - t0) * 1e6
        m = {
            "verb": "fork", "label": label, "n": n,
            "latency_us": int(t_setup),
            "status": "ok",
            "_respond": {"fork_children": n, "fork_len": fork_len,
                         "child_views": views, "fork_label": label},
        }
        self.detail.append(m)
        self._fork_label = label
        self._fork_n = n
        return m

    def post_verb(self, req, m):
        """Collect fork children markers after the go has gone out (the
        driver starts the children only then), then clean the worktrees."""
        if req["verb"] != "fork":
            return
        import json as _json
        n = m["n"]
        t0 = time.perf_counter()
        deadline = time.time() + 300
        markers = []
        last_done = None
        for i in range(1, n + 1):
            p = self.run_dir / "run" / f"child-{m['label']}-{i}.json"
            while not p.exists():
                if time.time() > deadline:
                    break
                time.sleep(0.5)
            if p.exists():
                markers.append(_json.loads(p.read_text()))
                last_done = time.perf_counter()
        m["children"] = markers
        if last_done is not None:
            m["children_done_us"] = int((last_done - t0) * 1e6)
        m["store_bytes_delta"] = self.dir_bytes("/wts") \
            if subprocess.run(["docker", "exec", self.cname, "test", "-d", "/wts"],
                              capture_output=True).returncode == 0 else 0
        if markers and len(markers) == n:
            m["status"] = "ok"
        else:
            m["status"] = "failed"
        self.dexec(["git", "-C", "/testbed", "worktree", "prune"], check=False)
        self.dexec(["rm", "-rf", "/wts"], check=False)
