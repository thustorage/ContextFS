# SPDX-License-Identifier: Apache-2.0
"""BranchFS + CRIU baseline adapter (process-level, no template pool).

Same CRIU machinery as the git-criu adapter (adapters_git.py); the fs
half rides branchfs FUSE mounts over the covered mutable scope.

Full-fs coverage (acceptance 2026-08-08): /testbed, /opt/miniconda3,
/tmp, /root (/var excluded — findings row). The vendored branchfs keys a
store to ONE base tree (BranchManager.base_path); its mount_branches map
+ the `.branchfs_ctl` `switch:<name>` command would let several
mountpoints show the SAME branch, but a branch only versions its own
store's base — so the four covered paths get one store each
(/work/branchfs-data/<key>), mounted at the real path, with the
checkpoint/rollback fs verbs applied as a group (same label per store):

  checkpoint k: driver quiescent → criu dump onto host-disk bind
                (--leave-running) → per mount: `branchfs create <k>`
                (freezes live state into branch k) + `branchfs create
                work-<k> -p <k>` (later work lands on the child branch,
                keeping k pristine).
  rollback k:   SIGKILL driver → per mount: `branchfs abort` (discards
                work-<k>, falls back to the frozen k) → criu restore
                (eager) → restored driver replays from k.
  fork N:       per child, per path: a mount on the path's store at a
                staging dir + a child branch from the checkpoint branch;
                the driver self-forks and binds the four staging mounts
                (private mount ns). By-reference economics preserved.

The conda env is served over FUSE like the other paths. --passthrough
is NOT used: with passthrough mappings, criu cannot re-open the dumped
process's FUSE-backed fds via /proc map_files/fd links (EIO — measured);
plain FUSE dumps fine, including a process mmap-executing from the mount
(R4 confinement-list finding). Plain FUSE only inflates exec-step wall
time, never the verb metrics.

Measured branchfs characteristics worth a findings row: each FUSE root
exposes `@<branch>` selector directories, so a fork child can read its
siblings'/parent's live branch states (isolation is by convention, not
by construction); and a store's branch deltas materialize base-tree
copies — the conda store reached 25 GB in one fanout cell (by-reference
within a branch's lifetime, by-value across branches).
"""
import json
import os
import subprocess
import time
from pathlib import Path

from adapters_git import GitCriuAdapter, du_bytes, wait_done_timeout_s

BRANCHFS_BIN = Path(
    "/home/zzh/agentvfs-public/baselines/branchfs/target/release/branchfs"
)

# covered path -> store key. One store per path: a branchfs store
# versions exactly one base tree (the bases sit at /base-ro/<key>).
COVERED_MOUNTS = {
    "/testbed": "testbed",
    "/opt/miniconda3": "conda",
    "/tmp": "tmp",
    "/root": "root",
}


def sh(cmd, check=True, **kw):
    return subprocess.run(cmd, check=check, **kw)


class BranchfsCriuAdapter(GitCriuAdapter):
    name = "branchfs-criu"
    CUMUL_ROOT_REPO = False   # fs coverage is branchfs, not git repos

    def __init__(self, cfg):
        super().__init__(cfg)
        self.cname = f"agentstate-branchfs-{os.getpid()}"
        self.store = "/work/branchfs-data"

    # ---------------------------------------------------------- helpers
    def _store_of(self, key):
        return f"{self.store}/{key}"

    # ------------------------------------------------- cumulative store
    def _cumul_binds(self):
        """Cumulative mode: the four branchfs stores relocate whole (one
        dir) under the shared base — per-cell, like the other container
        arms (a store is keyed to ONE base tree and carries branch state;
        sharing it across cells would leak the previous cell's branches)."""
        if not self.cumul_store:
            return []
        (self.cumul_store / "branchfs-data").mkdir(exist_ok=True)
        return ["-v", f"{self.cumul_store}/branchfs-data:{self.store}"]

    def cumulative_store_split(self):
        """fs = the branchfs stores; mem = the criu process dumps."""
        s = self.cumul_store
        if not s:
            return None, None, None
        mem = du_bytes(s / "criu-images")
        return du_bytes(s) - mem, mem, "fs=branchfs stores; mem=criu dumps"

    def bfs(self, key, *args, check=True):
        self.dexec(["/opt/branchfs"] + list(args)
                   + ["--storage", self._store_of(key)], check=check)

    def _mount_one(self, mp, key):
        """Mount the path's branchfs view at mp (real path or staging).
        Never --passthrough (criu-incompatible, see module docstring)."""
        self.dexec(["mkdir", "-p", mp, self._store_of(key)])
        self.dexec(["sh", "-c",
                    f"/opt/branchfs mount {mp} --base /base-ro/{key}"
                    f" --storage {self._store_of(key)}"
                    f" >> {self._store_of(key)}/daemon.log 2>&1 &"])
        deadline = time.time() + 30
        while time.time() < deadline:
            r = self.dexec_out(
                ["sh", "-c", f"grep -E 'branchfs {mp} fuse' /proc/mounts || true"],
                check=False)
            if "fuse" in r:
                return
            time.sleep(0.2)
        log = self.dexec_out(["tail", "-20", f"{self._store_of(key)}/daemon.log"],
                             check=False)
        raise RuntimeError(f"branchfs mount {mp} failed: {log[-300:]}")

    # ---------------------------------------------------------- overrides
    def _init_root_repo(self):  # fs coverage here is branchfs, not git
        pass

    def start_driver(self):
        env_prefix = f"export PATH={self.env_path}:$PATH && " if self.env_path else ""
        sh([
            "docker", "exec", "-d", "-e", "AGENTSTATE_MIRROR=/mirror",
            "-e", f"AGENTSTATE_CONDA_ENV={self.env_path or ''}",
            self.cname, "sh", "-c",
            # the driver runs the ROOTFS python3: its interpreter pages
            # must not be mmap'd from a branchfs mount — a branch switch
            # invalidates the daemon's open-file handles and the next
            # page-in of the interpreter kills the driver (no traceback;
            # measured). Steps still run the conda env via exec_env PATH;
            # they start after each switch and resolve fresh. criu dumps
            # the resulting tree fine (plain FUSE fds + mmaps).
            env_prefix + "cd /testbed && "
            "/usr/bin/python3 /work/replay_driver.py /work/annotated.jsonl "
            "--workspace /testbed --run-dir /work/run "
            f"--think-cap {self.cfg['think_cap']} "
            "> /work/run/driver.log 2>&1 & echo $! > /work/run/driver.pid",
        ])

    def prepare(self):
        super().prepare()
        sh(["docker", "cp", str(BRANCHFS_BIN), f"{self.cname}:/opt/branchfs"])
        self.dexec(["mkdir", "-p"]
                   + [f"/base-ro/{k}" for k in COVERED_MOUNTS.values()])
        # pristine ro bases: re-bind the live paths (incl. the two rootfs
        # binds) before the FUSE mounts shadow them
        for mp, key in COVERED_MOUNTS.items():
            self.dexec(["mount", "--bind", "-o", "ro", mp, f"/base-ro/{key}"])
        (self.run_dir / "branchfs-data").mkdir(exist_ok=True)
        for mp, key in COVERED_MOUNTS.items():
            self._mount_one(mp, key)

    def git(self, *args, wall=False):  # unused by this adapter
        raise NotImplementedError

    def git_rev(self):  # unused by this adapter
        raise NotImplementedError

    def _fs_checkpoint(self, label):
        """Group freeze: the checkpoint branch forks the CURRENT branch
        (`create` without -p would fork main — silently dropping
        everything written since the last checkpoint; measured) in every
        covered path's store, then a work-<label> child carries on."""
        t1 = time.perf_counter()
        cur = getattr(self, "_cur", "main")
        for mp, key in COVERED_MOUNTS.items():
            self.bfs(key, "create", label, mp, "-p", cur)
            self.bfs(key, "create", f"work-{label}", mp, "-p", label)
        self._cur = f"work-{label}"
        return (time.perf_counter() - t1) * 1e6

    def _fs_rollback(self, label):
        """Group abort: discards the work branch; every mount falls back
        to its frozen checkpoint branch."""
        t0 = time.perf_counter()
        for mp, key in COVERED_MOUNTS.items():
            self.bfs(key, "abort", mp)
        self._cur = label
        return (time.perf_counter() - t0) * 1e6

    def _fs_store_bytes(self):
        return self.dir_bytes(self.store)

    # ---------------------------------------------------------- fork
    def _fork(self, extra):
        """Per child, per path: a staging mount on the path's store with a
        child branch off the checkpoint branch; the driver self-forks and
        binds all four staging mounts (private mount ns).

        Latency note: covers the 16-mount setup only (~3–5 s); the
        children's suffix replay (~4–12 s) is measured separately in
        post_verb as children_done_us — NOT included, unlike the VM arms'
        block-until-done fork."""
        label = extra["label"]
        n = extra["n"]
        suffix = self.run_dir / f"fork-{label}-suffix.jsonl"
        fork_len = (len(suffix.read_text().splitlines()) if suffix.exists()
                    else 12)
        t0 = time.perf_counter()
        views = []
        for i in range(1, n + 1):
            staging = f"/bfs/{label}-c{i}"
            view = {}
            for mp, key in COVERED_MOUNTS.items():
                smp = f"{staging}/{key}"
                self._mount_one(smp, key)
                self.bfs(key, "create", f"child-{label}-{i}", smp,
                         "-p", self.last_ckpt)
                view[mp] = smp
            views.append(view)
        t_setup = (time.perf_counter() - t0) * 1e6
        return {
            "verb": "fork", "label": label, "n": n,
            "latency_us": int(t_setup),
            "status": "ok",
            "_respond": {"fork_children": n, "fork_len": fork_len,
                         "child_views": views, "fork_label": label,
                         "cov_tag": self.last_ckpt},
        }

    def post_verb(self, req, m):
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
        m["store_bytes_delta"] = self.dir_bytes(self.store)
        if markers and len(markers) == n:
            m["status"] = "ok"
        else:
            m["status"] = "failed"
        # cleanup child mounts (branches persist in the stores — branchfs
        # has no delete-branch verb; recorded characteristic)
        for i in range(1, n + 1):
            for key in COVERED_MOUNTS.values():
                self.dexec(["fusermount3", "-u", f"/bfs/{m['label']}-c{i}/{key}"],
                           check=False)
