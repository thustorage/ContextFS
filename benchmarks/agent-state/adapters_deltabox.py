# SPDX-License-Identifier: Apache-2.0
"""deltabox-sim baseline adapter — the DeltaBox mechanism simulation on the
real replay driver (sim spec 2026-08-06-deltabox-simulation-design.md;
arm name `deltabox-sim`, parent spec item 9).

The third fs backend on the shared CRIU orchestration layer (the sim
spec's "one orchestrator, three fs backends"): same privileged container
(agentstate-criu:questing) and stock-CRIU machinery as adapters_git.py /
adapters_branchfs.py; the fs half is DeltaFS-sim
(baselines/deltabox-sim/overlay_backend.py), driven in-container over
docker exec — overlay mounts must live in the container's mount
namespace. /testbed is a symlink to the live overlay mount /deltafs/ws
(base lower = the canonical rootfs testbed, bind-mounted read-only), so
the backend's umount -l + mount --move switch is visible to the driver
with no /testbed remount (the symlink re-resolves per lookup).

  checkpoint k: driver quiescent at its atverb wait -> criu dump to tmpfs
                (full dump per checkpoint — D6: cross-restore incremental
                chains are off-label for stock criu) -> SIGSTOP driver ->
                DeltaFS-sim layer switch (rename upper -> layers/k, fresh
                upper, stage-mount, umount -l, mount --move) -> SIGCONT.
                D7: the switch cannot overlap the dump (stock criu cannot
                resolve an fd through a detached mount), so the checkpoint
                total is dump+switch, never max(dump, switch).
  rollback k:   SIGKILL driver -> DeltaFS-sim reassembles k's layer stack
                (active upper discarded) -> criu restore (eager — D8) ->
                the restored driver is parked at k's go-wait ->
                go-<seq_k> posted with resume_step.
  fork N:       Topology A — per-child private fresh upper over the last
                checkpoint's shared frozen stack (fork_attach); the driver
                self-forks onto each view (private mount ns, bind at
                /testbed), replays the suffix slice, drops child markers.

New deviations on the real replay driver (beyond the sim spec's D1-D8):

  D9 template pool / async-warm cannot-express: the paper's fast restore
     (fork from the frozen template) and the §4.2.2 CoW pre-pay need the
     agent's checkpoint fork shim; the stock replay driver has none and
     adding one would distort the sibling arms sharing it. Every rollback
     is therefore the D8-eager CRIU slow path; the paper's 5.14 ms fast
     path stays paper-cited (deltabox-paper column).
  D10 fanout children fork from the ACTIVE driver at the fork verb (child
     memory = live state) instead of the checkpoint's frozen template;
     the fs half is unchanged Topology A. Between checkpoint and fork the
     annotation runs only the A1 verify probe, so the fs states agree.

Driver cwd stays on /work (never on the overlay): a cwd on the workspace
would pin a detached mount generation across a switch and fail the NEXT
criu dump (D7's can't-lookup-mount on the cwd reference). store_bytes_delta
= criu image dir bytes + DeltaFS-sim storage_bytes() (uppers + frozen
layers + fork uppers; the base lower is excluded, matching the sim's
mutable-store definition). The D2 frozen-layer sweep runs at teardown
into run/d2-sweep.json.
"""
import json
import os
import shutil
import subprocess
import time
from pathlib import Path

from adapters_git import CRIU_IMAGE
from adapters_branchfs import BranchfsCriuAdapter

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
OVERLAY_PY = REPO / "baselines/deltabox-sim/overlay_backend.py"

DROOT = "/deltafs"        # in-container backend root (bind, same cell dir)
DSRC = "/deltafs-src"     # in-container ro bind of the canonical testbed


def sh(cmd, check=True, **kw):
    return subprocess.run(cmd, check=check, **kw)


class DeltaboxSimAdapter(BranchfsCriuAdapter):
    name = "deltabox-sim"

    def __init__(self, cfg):
        super().__init__(cfg)
        self.cname = f"agentstate-deltabox-{os.getpid()}"

    # ---------------------------------------------------------- helpers
    def _backend_call(self, method, *args):
        """Run one OverlayBackend method in-container; returns its JSON
        result. Each call reopens the backend from its index.json; the
        mounts persist in the container's mount namespace."""
        code = ("import sys, json; sys.path.insert(0, '/opt/dbsim'); "
                "from overlay_backend import OverlayBackend; "
                f"b = OverlayBackend({DROOT!r}); "
                f"print(json.dumps(b.{method}(*{list(args)!r})))")
        return json.loads(self.dexec_out(["python3", "-c", code]))

    def _store_bytes(self):
        return self._backend_call("storage_bytes") \
            + self.dir_bytes("/criu-images")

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
        (cell / "deltafs").mkdir()
        envs = self.dexec_env_name(cell)
        self.env_path = f"/opt/miniconda3/envs/{envs}/bin"
        sh([
            "docker", "run", "-d", "--name", self.cname,
            "--init",                                 # tini as PID 1: reaps
            "--privileged", "--network", "none",
            "--tmpfs", "/criu-images:rw,exec,size=2g",
            "-v", f"{cell}/testbed:{DSRC}:ro",        # pristine base lower
            "-v", f"{cell}/deltafs:{DROOT}",
            "-v", f"{cell}/opt/miniconda3:/opt/miniconda3",
            "-v", f"{Path(self.cfg['mirror'])}:/mirror:ro",
            "-v", f"{self.run_dir}:/work",
            "--entrypoint", "sleep",
            CRIU_IMAGE, "infinity",
        ])
        sh(["docker", "cp", str(self.cfg["driver"]), f"{self.cname}:/work/replay_driver.py"])
        self.dexec(["mkdir", "-p", "/opt/dbsim"])
        sh(["docker", "cp", str(OVERLAY_PY), f"{self.cname}:/opt/dbsim/overlay_backend.py"])
        # base lower is a symlink to the ro bind (no second copy of the
        # testbed; DeltaFS never writes the base)
        self.dexec(["ln", "-sfn", DSRC, f"{DROOT}/base"])
        self._backend_call("storage_bytes")  # fresh init: mounts /deltafs/ws
        # /testbed becomes the live view; the symlink re-resolves onto the
        # new mount after every layer switch
        self.dexec(["sh", "-c", f"rm -rf /testbed && ln -s {DROOT}/ws /testbed"])
        # the base-lower files are host-owned, so in-container root needs
        # this (same as git-criu)
        self.dexec(["git", "config", "--global", "--add", "safe.directory", "/testbed"])

    def start_driver(self):
        env_prefix = f"export PATH={self.env_path}:$PATH && " if self.env_path else ""
        sh([
            "docker", "exec", "-d", "-e", "AGENTSTATE_MIRROR=/mirror",
            "-e", f"AGENTSTATE_CONDA_ENV={self.env_path or ''}",
            self.cname, "sh", "-c",
            # cwd on /work, never the overlay (see module docstring)
            env_prefix + "cd /work && "
            "python3 /work/replay_driver.py /work/annotated.jsonl "
            "--workspace /testbed --run-dir /work/run "
            f"--think-cap {self.cfg['think_cap']} "
            "> /work/run/driver.log 2>&1 & echo $! > /work/run/driver.pid",
        ])

    def teardown(self):
        # D2 frozen-layer sweep (findings evidence) before the cell goes
        try:
            sweep = {l: self._backend_call("check_frozen", l)
                     for l in self._backend_call("snapshot_labels")}
            (self.run_dir / "run").mkdir(exist_ok=True)
            (self.run_dir / "run" / "d2-sweep.json").write_text(json.dumps(sweep))
        except Exception:  # noqa: BLE001 — teardown is best-effort
            pass
        try:
            # umount the workspace + detach forks first, else the chown
            # below walks the live overlay view (copy-up storm)
            self._backend_call("close")
        except Exception:  # noqa: BLE001
            pass
        # overlay workdirs contain mode-000 dirs: rmtree needs both the
        # ownership change and the permission bits
        self.dexec(["sh", "-c",
                    f"chown -R {os.getuid()}:{os.getgid()} /work {DROOT} /opt/miniconda3"
                    f" && chmod -R u+rwX {DROOT}"], check=False)
        sh(["docker", "rm", "-f", self.cname], check=False, capture_output=True)
        if getattr(self, "cell", None) and self.cell.exists():
            shutil.rmtree(self.cell, ignore_errors=True)

    # ---------------------------------------------------------- verbs
    def _fs_checkpoint(self, label):
        """DeltaFS-sim layer switch with the driver re-stopped (D7: the
        switch cannot overlap the dump on stock criu)."""
        pid = self.driver_pid()
        self.dexec(["kill", "-STOP", str(pid)])
        try:
            return self._backend_call("checkpoint", label)
        finally:
            self.dexec(["kill", "-CONT", str(pid)])

    def _fs_rollback(self, label):
        """DeltaFS-sim stack reassembly (O(1) metadata, active upper
        discarded). Used by the inherited rollback protocol."""
        return self._backend_call("rollback", label)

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
        # appends to its log between dump and restore. Record the size;
        # the inherited rollback truncates back.
        log = self.run_dir / "run" / "driver.log"
        self.ckpt_log_size = getattr(self, "ckpt_log_size", {})
        self.ckpt_log_size[label] = log.stat().st_size if log.exists() else 0
        m = {
            "verb": "checkpoint", "label": label,
            "latency_us": int(t_dump + t_fs),
            "dump_us": int(t_dump), "fs_us": int(t_fs),
            "status": "ok" if dump_rc == 0 else "failed",
            "store_bytes_delta": self._store_bytes(),
        }
        self.detail.append(m)
        return m

    # _rollback is inherited from BranchfsCriuAdapter and is fully generic:
    # kill driver -> self._fs_rollback(label) (the hook above) -> log
    # archive/truncate -> criu restore (eager) -> go-<seq_k> + resume_step.

    # ---------------------------------------------------------- fork
    def _fork(self, extra):
        """Topology A on the real driver: per-child private upper over the
        last checkpoint's shared frozen stack; the driver self-forks onto
        each view (D10: active-driver fork instead of template fork)."""
        label = extra["label"]
        n = extra["n"]
        suffix = self.run_dir / f"fork-{label}-suffix.jsonl"
        fork_len = (len(suffix.read_text().splitlines()) if suffix.exists()
                    else 12)
        t0 = time.perf_counter()
        views = [self._backend_call("fork_attach", self.last_ckpt, f"{label}-c{i}")
                 for i in range(1, n + 1)]
        t_setup = (time.perf_counter() - t0) * 1e6
        m = {
            "verb": "fork", "label": label, "n": n,
            "latency_us": int(t_setup),
            "status": "ok",
            "_respond": {"fork_children": n, "fork_len": fork_len,
                         "child_views": views, "fork_label": label},
        }
        self.detail.append(m)
        return m

    def post_verb(self, req, m):
        """Collect child markers after the go, then drop the per-child
        uppers (fork_detach)."""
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
        m["store_bytes_delta"] = self._store_bytes()
        m["status"] = "ok" if markers and len(markers) == n else "failed"
        for i in range(1, n + 1):
            try:
                self._backend_call("fork_detach", f"{m['label']}-c{i}")
            except Exception:  # noqa: BLE001 — child cleanup is best-effort
                pass
