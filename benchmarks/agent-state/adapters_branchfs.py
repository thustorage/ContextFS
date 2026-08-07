# SPDX-License-Identifier: Apache-2.0
"""BranchFS + CRIU baseline adapter (process-level, no template pool).

Same CRIU machinery as the git-criu adapter (adapters_git.py); the fs
half rides a branchfs FUSE mount over /testbed:

  checkpoint k: driver quiescent → criu dump onto tmpfs
                (--leave-running) + `branchfs create <k>` (captures the
                current branch's content into the frozen branch k) +
                `branchfs create work-<k> -p <k>` (subsequent work lands
                on the child, keeping k pristine).
  rollback k:   SIGKILL driver → `branchfs abort` (discards work-<k>,
                mount switches back to the frozen k) → criu restore →
                restored driver replays from k.
  fork N:       v1 stamps cannot-express (child pid/mount-ns work is the
                follow-up).

Coverage finding (shared with git-criu): capture is scoped to the
workspace repo (/testbed). Mutations outside it — the conda env at
/opt/miniconda3 (pip installs) — escape checkpoint/rollback; recorded
as a limitation row for both process-level baselines.
"""
import json
import os
import shutil
import subprocess
import time
from pathlib import Path

from adapters_git import GitCriuAdapter

BRANCHFS_BIN = Path(
    "/home/zzh/agentvfs-public/baselines/branchfs/target/release/branchfs"
)


def sh(cmd, check=True, **kw):
    return subprocess.run(cmd, check=check, **kw)


class BranchfsCriuAdapter(GitCriuAdapter):
    name = "branchfs-criu"

    def __init__(self, cfg):
        super().__init__(cfg)
        self.cname = f"agentstate-branchfs-{os.getpid()}"
        self.store = "/work/branchfs-data"

    # ---------------------------------------------------------- helpers
    def bfs(self, *args, wall=False, check=True):
        t0 = time.perf_counter()
        self.dexec(["/opt/branchfs"] + list(args) +
                   ["--storage", self.store], check=check)
        return (time.perf_counter() - t0) * 1e6 if wall else None

    # ---------------------------------------------------------- overrides
    def prepare(self):
        super().prepare()
        # branchfs daemon: base tree read-only at /base-ro, FUSE view at
        # /testbed; branch data lands in the host-visible store dir
        (self.run_dir / "branchfs-data").mkdir(exist_ok=True)
        sh(["docker", "cp", str(BRANCHFS_BIN), f"{self.cname}:/opt/branchfs"])
        self.dexec(["mkdir", "-p", "/base-ro", self.store])
        self.dexec(["mount", "--bind", "/testbed", "/base-ro"])
        self.dexec(["sh", "-c",
                    f"/opt/branchfs mount /testbed --base /base-ro "
                    f"--storage {self.store} "
                    f"> {self.store}/daemon.log 2>&1 & echo $! > {self.store}/daemon.pid"])
        deadline = time.time() + 30
        while time.time() < deadline:
            r = self.dexec_out(
                ["sh", "-c", "grep -E 'branchfs /testbed fuse' /proc/mounts || true"],
                check=False)
            if "fuse" in r:
                break
            time.sleep(0.2)
        else:
            log = self.dexec_out(["tail", "-20", f"{self.store}/daemon.log"],
                                 check=False)
            raise RuntimeError(f"branchfs mount failed: {log[-300:]}")

    def git(self, *args, wall=False):  # unused by this adapter
        raise NotImplementedError

    def git_rev(self):  # unused by this adapter
        raise NotImplementedError

    def _fs_checkpoint(self, label):
        t1 = time.perf_counter()
        self.bfs("create", label, "/testbed")
        self.bfs("create", f"work-{label}", "/testbed", "-p", label)
        return (time.perf_counter() - t1) * 1e6

    def _fs_rollback(self, label):
        t0 = time.perf_counter()
        self.bfs("abort", "/testbed")
        return (time.perf_counter() - t0) * 1e6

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
        log = self.run_dir / "run" / "driver.log"
        self.ckpt_log_size = getattr(self, "ckpt_log_size", {})
        self.ckpt_log_size[label] = log.stat().st_size if log.exists() else 0
        m = {
            "verb": "checkpoint", "label": label,
            "latency_us": int(t_dump + t_fs),
            "dump_us": int(t_dump), "fs_us": int(t_fs),
            "status": "ok" if dump_rc == 0 else "failed",
            "store_bytes_delta": self.dir_bytes(f"/criu-images/{label}")
            + self.dir_bytes(self.store),
        }
        self.detail.append(m)
        return m

    def _rollback(self, label, extra):
        seq_k = self.ckpt_seq[label]
        t0 = time.perf_counter()
        self.dexec(["pkill", "-9", "-f", "replay_driver.py"], check=False)
        time.sleep(0.5)
        t_fs = self._fs_rollback(label)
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

    # ---------------------------------------------------------- fork
    def _fork(self, extra):
        """Children on per-child branchfs mounts: mount /testbed-c<i>
        over the same store, create child branch from the frozen
        checkpoint branch there; the driver self-forks onto each view."""
        label = extra["label"]
        n = extra["n"]
        suffix = self.run_dir / f"fork-{label}-suffix.jsonl"
        fork_len = (len(suffix.read_text().splitlines()) if suffix.exists()
                    else 12)
        t0 = time.perf_counter()
        views = []
        for i in range(1, n + 1):
            mp = f"/testbed-{label}-c{i}"
            self.dexec(["mkdir", "-p", mp])
            self.dexec(["sh", "-c",
                        f"/opt/branchfs mount {mp} --base /base-ro "
                        f"--storage {self.store} >> {self.store}/daemon.log 2>&1 &"])
            deadline = time.time() + 30
            while time.time() < deadline:
                r = self.dexec_out(
                    ["sh", "-c", f"grep -E 'branchfs {mp} fuse' /proc/mounts || true"],
                    check=False)
                if "fuse" in r:
                    break
                time.sleep(0.2)
            else:
                log = self.dexec_out(["tail", "-10", f"{self.store}/daemon.log"],
                                     check=False)
                raise RuntimeError(f"branchfs child mount {mp} failed: {log[-200:]}")
            self.bfs("create", f"child-{label}-{i}", mp, "-p", self.last_ckpt)
            views.append(mp)
        t_setup = (time.perf_counter() - t0) * 1e6
        return {
            "verb": "fork", "label": label, "n": n,
            "latency_us": int(t_setup),
            "status": "ok",
            "_respond": {"fork_children": n, "fork_len": fork_len,
                         "child_views": views, "fork_label": label},
        }

    def post_verb(self, req, m):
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
        m["store_bytes_delta"] = self.dir_bytes(self.store)
        m["status"] = "ok" if markers and len(markers) == n else "failed"
        # cleanup child mounts (branches persist in the store — branchfs
        # has no delete-branch verb; recorded characteristic)
        for i in range(1, n + 1):
            self.dexec(["fusermount3", "-u", f"/testbed-{m['label']}-c{i}"],
                       check=False)
