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
namespace.

Full-fs coverage (acceptance 2026-08-08): one DeltaFS-sim stack per
covered path — /testbed, /opt/miniconda3, /tmp, /root — each a backend
root /deltafs/<key> with its base lower bind-mounted read-only (the
canonical rootfs testbed / conda env), its live overlay at
/deltafs/<key>/ws, and a symlink at the real path that re-resolves onto
the new mount after every layer switch. This is MORE faithful to the
paper than the /testbed-only arm was: DeltaFS versions the whole guest
root. The coupled checkpoint switches all four stacks; rollback
reassembles all.

  checkpoint k: driver quiescent at its atverb wait -> criu dump to the
                host-disk bind (full dump per checkpoint — D6: cross-
                restore incremental chains are off-label for stock criu)
                -> SIGSTOP driver -> per-stack layer switch (rename
                upper -> layers/k, fresh upper, stage-mount, umount -l,
                mount --move) -> SIGCONT. D7: the switch cannot overlap
                the dump (stock criu cannot resolve an fd through a
                detached mount), so the checkpoint total is dump+switches,
                never max(dump, switch).
  rollback k:   SIGKILL driver -> per-stack reassembly of k's layer
                stack (active uppers discarded) -> criu restore (eager —
                D8) -> the restored driver is parked at k's go-wait ->
                go-<seq_k> posted with resume_step.
  fork N:       Topology A per stack — per-child private fresh upper
                over the last checkpoint's shared frozen stack
                (fork_attach); the driver self-forks and bind-mounts all
                four views (private mount ns), replays the suffix slice,
                drops child markers.

Deviations on the real replay driver (sim spec's D1-D8 plus):

  D9 template pool / async-warm cannot-express: the paper's fast restore
     (fork from the frozen template) and the §4.2.2 CoW pre-pay need the
     agent's checkpoint fork shim; the stock replay driver has none and
     adding one would distort the sibling arms sharing it. Every rollback
     is therefore the D8-eager CRIU slow path; the paper's 5.14 ms fast
     path stays paper-cited (deltabox-paper column).
  D10 fanout children fork from the ACTIVE driver at the fork verb (child
     memory = live state) instead of the checkpoint's frozen template;
     the fs half is unchanged Topology A. Between checkpoint and fork the
     annotation runs only probe steps, so the fs states agree.
  D11 detached background writers (the runtime probe's tickers, and any
     agent `cmd &`) outlive every rollback; because they append
     open-per-write, their post-switch writes land in the ACTIVE upper
     (the D2 frozen-layer sweep stays clean) and the memory↔fs skew
     shows up as counter gaps in the visible file instead. The D2 sweep
     runs at teardown into run/d2-sweep.json (per stack).

Driver cwd stays on /work (never on a covered path): a cwd on a versioned
mount would pin a detached generation across a switch and fail the NEXT
criu dump (D7's can't-lookup-mount on the cwd reference). Same rule for
the tickers (cwd=/). store_bytes_delta = criu image dir bytes + the sum
of DeltaFS-sim storage_bytes() over the four stacks (uppers + frozen
layers + fork uppers; base lowers excluded, matching the sim's
mutable-store definition). The D2 frozen-layer sweep runs at teardown
into run/d2-sweep.json (per stack).
"""
import json
import os
import shutil
import subprocess
import time
from pathlib import Path

from adapters_git import CRIU_IMAGE, du_bytes, wait_done_timeout_s
from adapters_branchfs import BranchfsCriuAdapter

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
OVERLAY_PY = REPO / "baselines/deltabox-sim/overlay_backend.py"

DROOT = "/deltafs"        # in-container backend roots (bind, same cell dir)
DSRC = "/deltafs-src"     # in-container ro binds of the canonical trees

# covered path -> stack key; backend root /deltafs/<key>, live view at
# /deltafs/<key>/ws, symlinked from the real path
COVERED_STACKS = {
    "/testbed": "testbed",
    "/opt/miniconda3": "conda",
    "/tmp": "tmp",
    "/root": "root",
}


def sh(cmd, check=True, **kw):
    return subprocess.run(cmd, check=check, **kw)


class DeltaboxSimAdapter(BranchfsCriuAdapter):
    name = "deltabox-sim"

    def __init__(self, cfg):
        super().__init__(cfg)
        self.cname = f"agentstate-deltabox-{os.getpid()}"

    # ---------------------------------------------------------- helpers
    def _backend_call(self, stack, method, *args):
        """Run one OverlayBackend method in-container; returns its JSON
        result. Each call reopens the backend from its index.json; the
        mounts persist in the container's mount namespace."""
        root = f"{DROOT}/{stack}"
        code = ("import sys, json; sys.path.insert(0, '/opt/dbsim'); "
                "from overlay_backend import OverlayBackend; "
                f"b = OverlayBackend({root!r}); "
                f"print(json.dumps(b.{method}(*{list(args)!r})))")
        return json.loads(self.dexec_out(["python3", "-c", code]))

    def _fs_store_bytes(self):
        return sum(self._backend_call(key, "storage_bytes")
                   for key in COVERED_STACKS.values())

    def cumulative_store_split(self):
        """fs = the deltafs layer stacks; mem = the criu process dumps."""
        s = self.cumul_store
        if not s:
            return None, None, None
        mem = du_bytes(s / "criu-images")
        return du_bytes(s) - mem, mem, "fs=deltafs stacks; mem=criu dumps"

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
        # cumulative mode: the stack roots + criu dumps relocate under the
        # shared base (per-cell — a shared stack would hand the next cell
        # the previous cell's layer state); the base-lower symlinks below
        # still resolve per-cell through the DSRC binds
        self.cumul_store = self._cumul_store_cell()
        if self.cumul_store:
            (self.cumul_store / "deltafs").mkdir(exist_ok=True)
        else:
            (cell / "deltafs").mkdir()
            (cell / "criu-images").mkdir()
        criu = (self.cumul_store / "criu-images") if self.cumul_store \
            else (cell / "criu-images")
        droot = (self.cumul_store / "deltafs") if self.cumul_store \
            else (cell / "deltafs")
        envs = self.dexec_env_name(cell)
        self.env_path = f"/opt/miniconda3/envs/{envs}/bin"
        sh([
            "docker", "run", "-d", "--name", self.cname,
            "--init",                                 # tini as PID 1: reaps
            "--privileged", "--network", "none",
            # same envelope as the VM arms' guests (2 vCPU / 2 GiB, no swap)
            "--memory=4g", "--memory-swap=4g", "--cpus=2",
            # dumps go to host disk, like the VM arms' snapshots (was tmpfs)
            "-v", f"{criu}:/criu-images",
            "-v", f"{cell}/testbed:{DSRC}/testbed:ro",
            "-v", f"{cell}/opt/miniconda3:{DSRC}/conda:ro",
            "-v", f"{droot}:{DROOT}",
            "-v", f"{Path(self.cfg['mirror'])}:/mirror:ro",
            "-v", f"{self.run_dir}:/work",
            "--entrypoint", "sleep",
            CRIU_IMAGE, "infinity",
        ])
        sh(["docker", "cp", str(self.cfg["driver"]), f"{self.cname}:/work/replay_driver.py"])
        self.dexec(["mkdir", "-p", "/opt/dbsim"])
        sh(["docker", "cp", str(OVERLAY_PY), f"{self.cname}:/opt/dbsim/overlay_backend.py"])
        # base lowers: symlinks to the ro binds for testbed/conda (no
        # second copy; DeltaFS never writes the base); an empty dir for
        # /tmp; a prepare-time capture of the image's /root
        for key in ("testbed", "conda"):
            self.dexec(["mkdir", "-p", f"{DROOT}/{key}"])
            self.dexec(["ln", "-sfn", f"{DSRC}/{key}", f"{DROOT}/{key}/base"])
        self.dexec(["sh", "-c",
                    f"mkdir -p {DROOT}/tmp/base {DROOT}/root/base"
                    f" && cp -a /root/. {DROOT}/root/base/"])
        for key in COVERED_STACKS.values():
            self._backend_call(key, "storage_bytes")  # fresh init: mounts ws
        # real paths become symlinks to the live views (re-resolve onto
        # the new mount after every layer switch); /root's image content
        # was captured into its base above
        for mp, key in COVERED_STACKS.items():
            self.dexec(["sh", "-c", f"rm -rf {mp} && ln -s {DROOT}/{key}/ws {mp}"])
        # the base-lower files are host-owned, so in-container root needs
        # this (same as git-criu)
        self.dexec(["git", "config", "--global", "--add", "safe.directory", "/testbed"])

    def start_driver(self):
        env_prefix = f"export PATH={self.env_path}:$PATH && " if self.env_path else ""
        sh([
            "docker", "exec", "-d", "-e", "AGENTSTATE_MIRROR=/mirror",
            "-e", f"AGENTSTATE_CONDA_ENV={self.env_path or ''}",
            self.cname, "sh", "-c",
            # cwd on /work, never a covered path (see module docstring);
            # and the driver runs the ROOTFS python3: its interpreter
            # mmaps must not sit on a versioned stack — after a layer
            # switch they reference a detached generation and the NEXT
            # criu dump fails with can't-lookup-mount (D7, measured on
            # the fanout shape where no restore refreshes them). Steps
            # still run the conda env via exec_env PATH.
            env_prefix + "cd /work && "
            "/usr/bin/python3 /work/replay_driver.py /work/annotated.jsonl "
            "--workspace /testbed --run-dir /work/run "
            f"--think-cap {self.cfg['think_cap']} "
            "> /work/run/driver.log 2>&1 & echo $! > /work/run/driver.pid",
        ])

    def teardown(self):
        from adapters_git import collect_coverage_probes
        collect_coverage_probes(self.run_dir)
        # D2 frozen-layer sweep per stack, before the cell goes
        try:
            sweep = {}
            for key in COVERED_STACKS.values():
                sweep[key] = {l: self._backend_call(key, "check_frozen", l)
                              for l in self._backend_call(key, "snapshot_labels")}
            (self.run_dir / "run").mkdir(exist_ok=True)
            (self.run_dir / "run" / "d2-sweep.json").write_text(json.dumps(sweep))
        except Exception:  # noqa: BLE001 — teardown is best-effort
            pass
        try:
            # umount the workspaces + detach forks first, else the chown
            # below walks the live overlay views (copy-up storm)
            for key in COVERED_STACKS.values():
                self._backend_call(key, "close")
        except Exception:  # noqa: BLE001
            pass
        # overlay workdirs contain mode-000 dirs: rmtree needs both the
        # ownership change and the permission bits
        self.dexec(["sh", "-c",
                    f"chown -R {os.getuid()}:{os.getgid()} /work {DROOT} /opt/miniconda3"
                    f" /criu-images"
                    f" && chmod -R u+rwX {DROOT}"], check=False)
        sh(["docker", "rm", "-f", self.cname], check=False, capture_output=True)
        if getattr(self, "cell", None) and self.cell.exists():
            shutil.rmtree(self.cell, ignore_errors=True)

    # ---------------------------------------------------------- verbs
    def _fs_checkpoint(self, label):
        """Coupled per-stack layer switches with the driver re-stopped
        (D7: the switch cannot overlap the dump on stock criu)."""
        pid = self.driver_pid()
        self.dexec(["kill", "-STOP", str(pid)])
        try:
            return sum(self._backend_call(key, "checkpoint", label)
                       for key in COVERED_STACKS.values())
        finally:
            self.dexec(["kill", "-CONT", str(pid)])

    def _fs_rollback(self, label):
        """Per-stack reassembly of k's stack (O(1) metadata, active
        uppers discarded). Used by the inherited rollback protocol."""
        t0 = time.perf_counter()
        for key in COVERED_STACKS.values():
            self._backend_call(key, "rollback", label)
        return (time.perf_counter() - t0) * 1e6

    # _checkpoint/_rollback are inherited from GitCriuAdapter via
    # BranchfsCriuAdapter: the shared skeleton calls the _fs_* hooks
    # above; the criu dump/restore protocol is identical.

    # ---------------------------------------------------------- fork
    def _fork(self, extra):
        """Topology A per stack: per-child private upper over the last
        checkpoint's shared frozen stacks; the driver self-forks and
        bind-mounts all four views (D10: active-driver fork instead of
        template fork).

        Latency note: covers fork_attach only (16 overlay mounts, ~1.1 s);
        the children's suffix replay is measured separately in post_verb
        as children_done_us — NOT included. Simulated fs semantics, so
        this is a nominal mechanism cost, not a performance claim."""
        label = extra["label"]
        n = extra["n"]
        suffix = self.run_dir / f"fork-{label}-suffix.jsonl"
        fork_len = (len(suffix.read_text().splitlines()) if suffix.exists()
                    else 12)
        t0 = time.perf_counter()
        views = []
        for i in range(1, n + 1):
            cid = f"{label}-c{i}"
            views.append({mp: self._backend_call(key, "fork_attach",
                                                 self.last_ckpt, cid)
                          for mp, key in COVERED_STACKS.items()})
        t_setup = (time.perf_counter() - t0) * 1e6
        m = {
            "verb": "fork", "label": label, "n": n,
            "latency_us": int(t_setup),
            "status": "ok",
            "_respond": {"fork_children": n, "fork_len": fork_len,
                         "child_views": views, "fork_label": label,
                         "cov_tag": self.last_ckpt},
        }
        self.detail.append(m)
        return m

    def post_verb(self, req, m):
        """Collect child markers after the go, then drop the per-child
        uppers (fork_detach per stack)."""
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
        m["store_bytes_delta"] = self._fs_store_bytes()
        if markers and len(markers) == n:
            m["status"] = "ok"
        else:
            m["status"] = "failed"
        for i in range(1, n + 1):
            for key in COVERED_STACKS.values():
                try:
                    self._backend_call(key, "fork_detach", f"{m['label']}-c{i}")
                except Exception:  # noqa: BLE001 — child cleanup is best-effort
                    pass
