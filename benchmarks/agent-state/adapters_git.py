# SPDX-License-Identifier: Apache-2.0
"""git worktree + CRIU baseline adapter (process-level, no template pool).

The "compose stock tools" baseline: fs state via git commits, process
state via stock CRIU 4.1.1 dumps of the replay driver. Runs inside
agentstate-criu:questing with the canonical rootfs bind-mounted; replay
is network-off against the mirror.

Full-fs coverage (acceptance 2026-08-08): the covered mutable scope is
/testbed, /opt/miniconda3, /tmp, /root (/var excluded as infra noise —
the coverage boundary is itself a findings row). TWO repos:
  - /testbed's own SWE-bench repo (as before) — it cannot join the /
    repo because git would add an embedded repo as a gitlink, and the
    trajectory's own `git log/diff` steps need it intact;
  - a repo at / covering /opt/miniconda3 + /tmp + /root via
    .git/info/exclude (/* + negations; git never descends /proc, /sys,
    /criu-images, /work, /mirror). `git clean` on it is -fd WITHOUT -x:
    ignored == excluded == protected.

  checkpoint k: driver quiescent (atverb) → criu dump onto host-disk
                bind (--leave-running) + git add -A / commit in BOTH
                repos → label = (sha, sha_root). The per-checkpoint
                add cost over the 1.6 GB conda env is the pairing-glue
                finding and lands in the fs_us split.
  rollback k:   SIGKILL driver → git reset --hard + clean in both repos →
                criu restore (eager; deltabox-sim D8 convention) → the
                restored driver is parked at checkpoint k's go-wait →
                go-<seq_k> posted → it replays from there.
  fork N:       per child: one worktree per repo; the driver self-forks
                and bind-mounts all four covered paths from the worktrees
                (private mount ns). Full-scope worktrees are BY-VALUE
                (conda copied per child) — the A4 fork-economics finding.
                v6.1: the driver also re-exports the main /testbed repo
                inside the child ns (/main-testbed) and repairs the
                worktree .git pointer prefix (a pointer FILE holding the
                parent's absolute gitdir path dangles in the child, where
                /testbed IS the worktree — every child git command died
                rc=128 in v6), and /testbed's git-ignored artifacts are
                overlaid by value (worktrees materialize tracked bytes
                only; matplotlib children need their in-place .so set).

Store/RSS deltas: dump-dir bytes, .git bytes after commit, driver RSS.
"""
import json
import os
import shutil
import subprocess
import time
from pathlib import Path

CRIU_IMAGE = "agentstate-criu:questing"


def wait_done_timeout_s(default):
    """Workload-completion deadline (the gate wraps the whole cell in its
    own external timeout). Defaults preserve the counted-matrix
    calibration; the requests side-matrix's multi-hour trajectories need
    AGENTSTATE_WAIT_DONE_TIMEOUT_S set to the cell budget — gate14
    exports it per cell."""
    return int(os.environ.get("AGENTSTATE_WAIT_DONE_TIMEOUT_S", str(default)))


def cumulative_enabled():
    """AS_CUMULATIVE=1 (or harness.py --cumulative; either enables): one
    persistent store base per arm shared by every cell of the run — no
    inter-cell store teardown, sandboxes/containers still die on their own
    lifecycle. The harness samples du into out/cumulative.csv after every
    verb and instance (metric: cumulative storage overhead, approved
    2026-08-24)."""
    return os.environ.get("AS_CUMULATIVE", "") not in ("", "0", "false", "off")


def cumulative_store_root():
    """The run's shared store base. AS_CUMULATIVE_STORE wins verbatim;
    otherwise harness.py resolves the default once per out-dir (stamped
    marker) and exports the same var before any adapter runs."""
    return Path(os.environ["AS_CUMULATIVE_STORE"])


def du_bytes(path):
    """Apparent bytes of a file or tree (lstat sizes, the
    adapters_agentenv.snap_store_bytes precedent; dir inodes not
    counted)."""
    p = Path(path)
    try:
        if p.is_file():
            return p.stat().st_size
    except OSError:
        return 0
    total = 0
    for root, _, files in os.walk(p):
        for f in files:
            try:
                total += os.lstat(os.path.join(root, f)).st_size
            except OSError:
                pass
    return total


def sh(cmd, check=True, **kw):
    return subprocess.run(cmd, check=check, **kw)


def sh_out(cmd, **kw):
    kw.setdefault("check", True)
    return subprocess.run(cmd, capture_output=True, text=True, **kw).stdout.strip()


def image_name(iid, arch="x86_64"):
    return f"swebench/sweb.eval.{arch}.{iid.lower().replace('__', '_1776_')}:latest"


# covered mutable scope for the full-fs arms (findings note: /var is
# excluded as infra noise — the coverage boundary is itself a finding)
COVERED = ["/testbed", "/opt/miniconda3", "/tmp", "/root"]


def collect_coverage_probes(run_dir):
    """Parse COVERAGE-PROBE lines from every driver log under run/ into
    run/coverage-probes.json (restored lineages leave their prints in the
    per-rollback archived logs). Adapters call this in teardown."""
    import glob
    rows = []
    for log in sorted(glob.glob(str(Path(run_dir) / "run" / "*.log"))):
        try:
            with open(log, errors="replace") as fh:
                for line in fh:
                    if "COVERAGE-PROBE " in line:
                        try:
                            d = json.loads(line.split("COVERAGE-PROBE ", 1)[1])
                        except json.JSONDecodeError:
                            continue
                        d["log"] = os.path.basename(log)
                        rows.append(d)
        except OSError:
            continue
    if rows:
        (Path(run_dir) / "run" / "coverage-probes.json").write_text(
            json.dumps(rows, indent=1) + "\n")
    return rows


class GitCriuAdapter:
    name = "git-criu"
    # cumulative mode: this arm relocates its TWO git repos beside the
    # criu-images under the shared base (branchfs/deltabox carry no git
    # repos — their fs coverage is their own store)
    CUMUL_ROOT_REPO = True

    def __init__(self, cfg):
        self.cfg = cfg
        self.iid = cfg["instance"]
        self.run_dir = cfg["run_dir"]
        self.cname = f"agentstate-git-{os.getpid()}"
        self.ckpt_seq = {}
        self.ckpt_sha = {}
        self.detail = []
        self.cumul_store = None

    # ---------------------------------------------------------- helpers
    def dexec(self, argv, check=True, **kw):
        return sh(["docker", "exec", self.cname] + argv, check=check, **kw)

    def dexec_out(self, argv, **kw):
        return sh_out(["docker", "exec", self.cname] + argv, **kw)

    def driver_pid(self):
        return int((self.run_dir / "run" / "driver.pid").read_text().strip())

    def git(self, *args, wall=False, repo="/testbed"):
        t0 = time.perf_counter()
        self.dexec(["git", "-C", repo, "-c", "user.email=a@b",
                    "-c", "user.name=traj"] + list(args))
        return (time.perf_counter() - t0) * 1e6 if wall else None

    def dir_bytes(self, path):
        return int(self.dexec_out(["du", "-sb", path]).split()[0])

    # ------------------------------------------------- cumulative store
    def _cumul_store_cell(self):
        """The cell's dir under the run's shared store base (cumulative
        mode; None when off). Holds the cell's persistent legs — criu
        dumps + the arm's fs store — so the cell dir itself stays pure
        sandbox and dies at teardown as always (only the storage
        persists). Per-cell (not per-instance): a fresh cell must start
        from clean logical state — shared label dirs would collide and a
        shared repo/replay would see the previous cell's commits."""
        if not cumulative_enabled():
            return None
        d = cumulative_store_root() / self.name / f"{self.run_dir.name}.{os.getpid()}"
        (d / "criu-images").mkdir(parents=True, exist_ok=True)
        return d

    def _cumul_binds(self):
        """Extra docker binds for cumulative mode (store legs relocated
        out of the cell). Base: the two git repos."""
        if not self.cumul_store or not self.CUMUL_ROOT_REPO:
            return []
        return ["-v", f"{self.cumul_store}/root.git:/.git",
                "-v", f"{self.cumul_store}/testbed.git:/testbed/.git"]

    def cumulative_store_paths(self):
        return [self.cumul_store] if self.cumul_store else []

    def cumulative_store_split(self):
        """fs = the git repos; mem = the criu process dumps."""
        s = self.cumul_store
        if not s:
            return None, None, None
        mem = du_bytes(s / "criu-images")
        return du_bytes(s) - mem, mem, "fs=git repos; mem=criu dumps"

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
        self.cumul_store = self._cumul_store_cell()
        if not self.cumul_store:
            (cell / "criu-images").mkdir()
        elif self.CUMUL_ROOT_REPO:
            # the testbed repo joins the persistent legs (moved out of the
            # sandbox copy; the empty dir stays as the nested-bind
            # mountpoint); the / repo inits straight into its bind below
            shutil.move(str(cell / "testbed" / ".git"),
                        str(self.cumul_store / "testbed.git"))
            (cell / "testbed" / ".git").mkdir()
        criu = (self.cumul_store / "criu-images") if self.cumul_store \
            else (cell / "criu-images")
        envs = self.dexec_env_name(cell)
        self.env_path = f"/opt/miniconda3/envs/{envs}/bin"
        sh([
            "docker", "run", "-d", "--name", self.cname,
            "--init",                                 # tini as PID 1: reaps
            # zombies — a killed driver must not pin pids for criu restore
            "--privileged", "--network", "none",
            # same envelope as the VM arms' guests (2 vCPU / 4 GiB, no swap;
            # raised from 2 GiB 2026-08-10, matrix.json envelope amendment)
            "--memory=4g", "--memory-swap=4g", "--cpus=2",
            # dumps go to host disk, like the VM arms' snapshots (was tmpfs)
            "-v", f"{criu}:/criu-images",
            *self._cumul_binds(),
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
        self._init_root_repo()

    def _init_root_repo(self):
        """The / repo covers /opt/miniconda3 + /tmp + /root (/testbed keeps
        its own repo — an embedded repo would be added as a gitlink).
        Exclude prunes every other top-level dir, so git never descends
        /proc, /sys, /criu-images, /work, /mirror. The initial add hashes
        the whole conda env once, off the verb path; its cost is recorded.
        """
        self.dexec(["git", "-C", "/", "init", "-q"])
        self.dexec_out(["sh", "-c",
                        "cat > /.git/info/exclude <<'EOF'\n"
                        "/*\n"
                        "!/opt\n"
                        "/opt/*\n"
                        "!/opt/miniconda3\n"
                        "!/tmp\n"
                        "!/root\n"
                        "EOF"])
        t0 = time.perf_counter()
        self.git("add", "-A", repo="/")
        self.git("commit", "-q", "-m", "base", repo="/")
        us = int((time.perf_counter() - t0) * 1e6)
        (self.run_dir / "run").mkdir(exist_ok=True)
        (self.run_dir / "run" / "prepare-notes.json").write_text(json.dumps(
            {"root_repo_initial_add_us": us}))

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
            # /usr/bin/python3 (rootfs), not bare python3: the conda env's
            # own python can be 3.6 with an ASCII default encoding →
            # UnicodeDecodeError on UTF-8 trajectories (v5 cause D2, django).
            # branchfs/deltabox already override the same way.
            env_prefix + "cd /testbed && "
            "/usr/bin/python3 /work/replay_driver.py /work/annotated.jsonl "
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
            if time.time() - t0 > wait_done_timeout_s(3600):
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
        collect_coverage_probes(self.run_dir)
        if os.environ.get("AGENTSTATE_KEEP_CELL"):
            # debug knob: leave the container + cell for postmortem
            return
        self.dexec(["chown", "-R", f"{os.getuid()}:{os.getgid()}", "/work",
                    "/criu-images", "/testbed", "/opt/miniconda3"],
                   check=False)
        sh(["docker", "rm", "-f", self.cname], check=False, capture_output=True)
        if getattr(self, "cell", None) and self.cell.exists():
            shutil.rmtree(self.cell, ignore_errors=True)

    # ---------------------------------------------------------- verbs
    # fs hooks — overridden per arm (git repos / branchfs mounts /
    # deltabox stacks); the CRIU + protocol skeleton is shared.
    def _fs_checkpoint(self, label):
        t1 = time.perf_counter()
        self.git("add", "-A")
        self.git("commit", "-q", "-m", label, "--allow-empty")
        sha = self.git_rev()
        t_tb = (time.perf_counter() - t1) * 1e6
        t2 = time.perf_counter()
        # the / repo: /opt/miniconda3 + /tmp + /root — the conda add scan
        # is the pairing-glue cost, kept in its own split
        self.git("add", "-A", repo="/")
        self.git("commit", "-q", "-m", label, "--allow-empty", repo="/")
        sha_root = self.git_rev(repo="/")
        self._fs_split = {"fs_testbed_us": int(t_tb),
                          "fs_rootrepo_us": int((time.perf_counter() - t2) * 1e6)}
        self.ckpt_sha[label] = (sha, sha_root)
        return t_tb + self._fs_split["fs_rootrepo_us"]

    def _fs_rollback(self, label):
        sha, sha_root = self.ckpt_sha[label]
        t0 = time.perf_counter()
        self.git("reset", "--hard", "-q", sha)
        self.git("clean", "-fdxq")
        # the / repo: clean WITHOUT -x — ignored == excluded == protected
        # (/proc, /sys, /criu-images, /work must survive the clean)
        self.git("reset", "--hard", "-q", sha_root, repo="/")
        self.git("clean", "-fdq", repo="/")
        return (time.perf_counter() - t0) * 1e6

    def _fs_store_bytes(self):
        return self.dir_bytes("/testbed/.git") + self.dir_bytes("/.git")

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
        t_fs = self._fs_checkpoint(label)
        self.ckpt_seq[label] = seq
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
            **getattr(self, "_fs_split", {}),
            "status": "ok" if dump_rc == 0 else "failed",
            "store_bytes_delta": self.dir_bytes(f"/criu-images/{label}")
            + self._fs_store_bytes(),
        }
        self.detail.append(m)
        return m

    def git_rev(self, repo="/testbed"):
        return self.dexec_out(["git", "-C", repo, "rev-parse", "HEAD"])

    def _rollback(self, label, extra):
        seq_k = self.ckpt_seq[label]
        t0 = time.perf_counter()
        self.dexec(["pkill", "-9", "-f", "replay_driver.py"], check=False)
        time.sleep(0.5)
        t_fs = self._fs_rollback(label)
        # criu refuses to restore an fd whose backing file changed size:
        # archive the log and truncate it back to its dump-time size.
        # The file is root-owned by the container driver — operate in-container.
        self.dexec(["sh", "-c",
                    f"cp /work/run/driver.log /work/run/driver-archived-{label}.log 2>/dev/null; "
                    f"truncate -s {self.ckpt_log_size.get(label, 0)} /work/run/driver.log"],
                   check=False)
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
        self._restore_n = getattr(self, "_restore_n", 0) + 1
        go.write_text(json.dumps({"ok": True,
                                  "resume_step": extra.get("resume_step"),
                                  # names the restored lineage for the rc
                                  # comparator (restore1, restore2, ...)
                                  "lineage": f"restore{self._restore_n}"}))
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
    def _overlay_ignored(self, wt):
        """Copy /testbed's git-IGNORED files into the worktree, by value.
        `git worktree add` materializes tracked bytes only, but the live
        /testbed also carries ignored build artifacts (matplotlib's
        in-place .so set, 81 MB) that suffix steps import — without them
        children diverge from the parent's first pass (ImportError, v6
        matplotlib fanout orig 51). tar-to-tar preserves modes, symlinks
        and ownership; the empty set is a no-op (tar refuses an empty
        archive). Runs inside the fork's timed setup: the copy is part of
        the honest by-value child materialization (~1% of the conda
        worktree cost)."""
        self.dexec(["sh", "-c",
                    # list lands under /wts (excluded from the / repo):
                    # /tmp is tracked there — a scratch file would leak
                    # into later checkpoint commits
                    "git -C /testbed ls-files -z -o -i --exclude-standard "
                    "> /wts/.fork-ignored && "
                    "if [ -s /wts/.fork-ignored ]; then "
                    "tar --null -C /testbed -cf - -T /wts/.fork-ignored | "
                    f"tar -C {wt} -xf -; fi"])

    def _fork(self, extra):
        """Driver self-forks N children; per child one worktree per repo,
        all four covered paths bind-mounted from them in a private mount
        ns. The rootfs worktree materializes the conda env BY VALUE — that
        per-child copy cost is the A4 fork-economics finding.

        Child git citizenship (v6.1): the payload's child_main_binds tells
        the driver to re-export the main /testbed repo at /main-testbed
        inside each child's mount ns BEFORE the worktree bind hides it,
        then rewrite the worktree's .git pointer prefix to the
        child-visible path (repair verified against git 2.51: log/status/
        diff/branch all work in children; the admin dir's commondir ../..
        resolves through the re-export). No .git bytes are copied into
        children, so the fork cost model is unchanged. REF-SHARING CAVEAT:
        the child's repo resolves refs through the MAIN repo's shared
        namespace — a ref-writing child step (branch/tag/stash) would be
        visible to the parent and siblings; the current suffixes only use
        read-only git (log/diff/status) plus per-worktree state (HEAD,
        index), which is private. The rootfs repo needs no repair: only
        its worktree's SUBDIRS are bound in the child, so /.git stays
        visible and that pointer never dangles.

        Latency note: covers worktree materialization only (dominant cost,
        41–51 s); the children's suffix replay (~1–2 s) is measured
        separately in post_verb as children_done_us — NOT included,
        unlike the VM arms' block-until-done fork."""
        label = extra["label"]
        n = extra["n"]
        sha, sha_root = self.ckpt_sha[self.last_ckpt]
        suffix = self.run_dir / f"fork-{label}-suffix.jsonl"
        fork_len = (len(suffix.read_text().splitlines()) if suffix.exists()
                    else 12)
        t0 = time.perf_counter()
        self.dexec(["mkdir", "-p", "/wts"])
        views = []
        for i in range(1, n + 1):
            base = f"/wts/{label}-c{i}"
            self.dexec(["git", "-C", "/testbed", "-c", "user.email=a@b",
                        "-c", "user.name=traj",
                        "worktree", "add", "--detach", f"{base}/tb", sha])
            self._overlay_ignored(f"{base}/tb")
            self.dexec(["git", "-C", "/", "-c", "user.email=a@b",
                        "-c", "user.name=traj",
                        "worktree", "add", "--detach", f"{base}/rootfs", sha_root])
            views.append({"/testbed": f"{base}/tb",
                          "/opt/miniconda3": f"{base}/rootfs/opt/miniconda3",
                          "/tmp": f"{base}/rootfs/tmp",
                          "/root": f"{base}/rootfs/root"})
        t_setup = (time.perf_counter() - t0) * 1e6
        m = {
            "verb": "fork", "label": label, "n": n,
            "latency_us": int(t_setup),
            "status": "ok",
            "_respond": {"fork_children": n, "fork_len": fork_len,
                         "child_views": views, "fork_label": label,
                         # [child-side path, parent-side repo] re-exports
                         # for the driver's worktree-link repair (git-criu
                         # only; other arms omit the field → no repair)
                         "child_main_binds": [["/main-testbed", "/testbed"]],
                         "cov_tag": self.last_ckpt},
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
        deadline = time.time() + wait_done_timeout_s(300)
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
        self.dexec(["git", "-C", "/", "worktree", "prune"], check=False)
        self.dexec(["rm", "-rf", "/wts"], check=False)
