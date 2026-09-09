#!/usr/bin/env python3
"""adapters_toolathlon — Toolathlon arms for the agent-state harness.

Trajectories: benchmarks/toolathlon-gen/frozen (pi agent +
deepseek-v4-flash, generated 2026-09-09; see toolathlon-gen/README.md).
Per-task environment = ONE shared local derivative image for all 15 tasks
(toolathlon-task-image-agentstate:20260909, built by toolathlon-gen/
Dockerfile.agentstate from lockon0927/toolathlon-task-image:1016beta with
the document/office python stack preinstalled — openpyxl, pandas,
pdfplumber, python-docx, python-pptx, PyPDF2, PyMuPDF, xlrd, Pillow, plus
unzip/poppler-utils — so replay is network-off clean) + the task's seeded
workspace. Registry: benchmarks/toolathlon-gen/toolathlon-tasks.json
(schema {schema, image, image_digest, workspace, user, tasks} — image and
workspace are task-shared, per-task content is the workspace only).

  ta-null        no state capture; plain docker --network none. The rc
                 reference arm (validate_rcs reads <iid>.ta-null.linear).
                 The workspace is NOT baked into the image: it is seeded
                 host-side (seed_workspace.py — Toolathlon
                 initial_workspace + the task's own preprocess +
                 seed_extra) into <run_dir>/workspace and bind-mounted at
                 /workspace. The image is local-only and digest-pinned;
                 never pulled — prepare fails loud if it is absent.
  ta-agentvfs-fc per-task RAFS packs built by fc_fixture_toolathlon.sh.
                 Everything else is FcAgentvfsAdapter unchanged.
  ta-agentenv-fc AgentENV cold-create from the per-task local-registry
                 image (localhost:5050/toolathlon-ta-<iid>:<tag>, pushed by
                 toolathlon_agentenv_images.sh — the seeded workspace rides
                 the image, AgentENV has no bind mounts). No conda probe,
                 no mirror staging; /testbed probe dir is mkdir'd at
                 prepare.

Matrix membership: only replay_class=clean tasks enter matrices (14/15 —
zero-divergence offline replay). cooking-guidance is 'low' (one
env-sensitive read-only probe step) and is excluded.
"""
import json
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]

sys.path.insert(0, str(HERE))
from adapters_git import collect_coverage_probes, cumulative_enabled, \
    cumulative_store_root, wait_done_timeout_s  # noqa: E402
from adapters_fc import FIX as FC_FIX, FcAgentvfsAdapter  # noqa: E402
from adapters_agentenv import AgentenvFcAdapter, api as aenv_api, \
    TTL as AENV_TTL, GRUN as AENV_GRUN  # noqa: E402

REGISTRY = json.loads(
    (REPO / "benchmarks/toolathlon-gen/toolathlon-tasks.json").read_text())
SEEDER = REPO / "benchmarks/toolathlon-gen/seed_workspace.py"


def task_cfg(iid):
    entry = (REGISTRY.get("tasks") or {}).get(iid)
    if not entry:
        n = len(REGISTRY.get("tasks") or {})
        raise KeyError(f"{iid} not in toolathlon-tasks.json "
                       f"({n} tasks registered)")
    return entry


def image_ref():
    """The one shared image, digest-pinned when the registry carries a
    digest (resolves against the local docker store)."""
    img = REGISTRY["image"]
    dig = REGISTRY.get("image_digest") or ""
    return f"{img}@{dig}" if dig else img


def workspace():
    return REGISTRY.get("workspace") or "/workspace"


def registry_image(iid):
    """Per-task AgentENV image: the shared derivative + the task's seeded
    workspace, pushed to the local registry (host port 5050) by
    toolathlon_agentenv_images.sh under the derivative image's tag."""
    tag = REGISTRY["image"].rsplit(":", 1)[-1]
    return f"localhost:5050/toolathlon-ta-{iid}:{tag}"


def sh(cmd, check=True, **kw):
    return subprocess.run(cmd, check=check, **kw)


class TaNullAdapter:
    """No state capture. Verbs are measured as no-ops (A0 control row)."""

    name = "ta-null"

    def __init__(self, cfg):
        self.cfg = cfg
        self.cname = None
        self.run_dir = cfg["run_dir"]

    def prepare(self):
        image = image_ref()
        # local-only derivative image: a pull of this name@digest would go
        # to a registry that does not serve it — fail loud with the build
        # pointer instead of trying
        r = subprocess.run(["docker", "image", "inspect", image],
                           capture_output=True, text=True)
        if r.returncode != 0:
            raise RuntimeError(
                f"{image} is not present locally — build it from "
                f"benchmarks/toolathlon-gen/Dockerfile.agentstate "
                f"(docker image inspect rc={r.returncode}: "
                f"{(r.stderr or r.stdout).strip()[-200:]})")
        shutil.copy2(self.cfg["driver"], self.run_dir / "replay_driver.py")
        os.chmod(self.run_dir / "run", 0o777)
        # the workspace is not baked into the image: seed the task's tree
        # host-side (initial_workspace + preprocess + seed_extra) and mount
        # it; its one-line JSON summary lands in the run dir for forensics
        seed = subprocess.run(
            ["python3", str(SEEDER), self.cfg["instance"],
             "--out", str(self.run_dir / "workspace")],
            cwd=REPO, capture_output=True, text=True)
        if seed.returncode != 0:
            raise RuntimeError(
                f"seed_workspace failed rc={seed.returncode}: "
                f"{(seed.stderr or seed.stdout).strip()[-500:]}")
        (self.run_dir / "seed-workspace.json").write_text(seed.stdout)
        self.cname = f"agentstate-tanull-{os.getpid()}"
        sh([
            "docker", "run", "-d", "--name", self.cname,
            "--network", "none",                    # replay is network-off
            "--entrypoint", "",                     # our cmd, not the base's
            "-v", f"{self.run_dir}:/work",
            "-v", f"{self.run_dir / 'workspace'}:/workspace",
            image, "sleep", "infinity",
        ])
        # annotate.py's PROBE_FILE lives at /testbed on every arm; create as
        # root so a non-root default user could still write it
        sh(["docker", "exec", "-u", "0", self.cname,
            "sh", "-c", "mkdir -p /testbed && chmod 0777 /testbed"])

    def start_driver(self):
        # driver stdout/stderr land in the host-visible run dir; runs as the
        # image's default user (root — the generation-time user)
        sh([
            "docker", "exec", "-d",
            "-e", "AGENTSTATE_CONDA_ENV=/usr/bin",   # no conda in the image
            self.cname,
            "sh", "-c",
            f"python3 /work/replay_driver.py /work/annotated.jsonl "
            f"--workspace {workspace()} --run-dir /work/run "
            f"--think-cap {self.cfg['think_cap']} "
            f"> /work/run/driver.log 2>&1",
        ])

    def at_verb(self, verb, extra):
        t0 = time.perf_counter()
        return {"verb": verb,
                "latency_us": int((time.perf_counter() - t0) * 1e6),
                "status": "cannot-express" if verb == "fork" else "ok",
                "store_bytes_delta": 0, "rss_bytes_delta": 0}

    def cumulative_store_paths(self):
        if not cumulative_enabled():
            return []
        p = cumulative_store_root() / self.name
        p.mkdir(parents=True, exist_ok=True)
        return [p]

    def cumulative_store_split(self):
        if not cumulative_enabled():
            return None, None, None
        return None, None, "no store (control arm)"

    def _driver_running(self):
        # host-side process check: plain `docker top` only (field-restricted
        # ps output is rejected by this docker — "Couldn't find PID field in
        # ps output")
        r = subprocess.run(["docker", "top", self.cname],
                           capture_output=True, text=True)
        return "replay_driver.py" in r.stdout

    def wait_done(self):
        t0 = time.time()
        gone_once = False
        time.sleep(3)  # startup: python import + driver init
        while not (self.run_dir / "run" / "steps-log.csv").exists():
            if time.time() - t0 > wait_done_timeout_s(3600):
                raise TimeoutError("driver never finished")
            if not self._driver_running():
                if gone_once:
                    log = self.run_dir / "run" / "driver.log"
                    tail = (log.read_text()[-2000:]
                            if log.exists() else "(no driver.log)")
                    raise RuntimeError(f"driver died mid-run:\n{tail}")
                gone_once = True
                time.sleep(8)
                continue
            gone_once = False
            time.sleep(2)

    def teardown(self):
        if self.cname:
            sh(["docker", "rm", "-f", self.cname], check=False,
               capture_output=True)
        collect_coverage_probes(self.run_dir)


class TaFcAdapter(FcAgentvfsAdapter):
    """ta-agentvfs-fc: per-task RAFS packs from the shared Toolathlon image
    + the seeded workspace (fc_fixture_toolathlon.sh)."""

    name = "ta-agentvfs-fc"

    def _fixture_dir(self):
        return FC_FIX / f"ta-{self.iid}"

    def _build_fixture(self, dax):
        argv = ["bash", str(HERE / "fc_fixture_toolathlon.sh"), self.iid]
        if dax:
            argv.append("--dax")
        subprocess.run(argv, check=True)


class TaAgentenvAdapter(AgentenvFcAdapter):
    """ta-agentenv-fc: AgentENV cold-create from the per-task Toolathlon
    image (seeded workspace baked in by toolathlon_agentenv_images.sh)."""

    name = "ta-agentenv-fc"

    def prepare(self):
        t0 = time.perf_counter()
        sb = aenv_api("POST", "/sandboxes-cold",
                      {"image": registry_image(self.iid),
                       "timeout": AENV_TTL,
                       # env override for OOM triage (the TB precedent)
                       "memoryMB": int(os.environ.get(
                           "AGENTVFS_TA_AENV_MEM_MB", self.MEM_MB)),
                       "autoPause": False,
                       "allowInternetAccess": False},  # replay is network-off
                      timeout=3600)  # first use converts the OCI image
        self.sid = sb["sandboxID"]
        self.prepare_s = round(time.perf_counter() - t0, 1)
        self._wait_envd(self.sid)
        self._put("/work/replay_driver.py",
                  Path(self.cfg["driver"]).read_bytes())
        self._put("/work/annotated.jsonl",
                  (self.run_dir / "annotated.jsonl").read_bytes())
        self.conda_env = ""            # no conda in the Toolathlon image
        # annotate.py's PROBE_FILE lives at /testbed on every arm
        rc, out = self._exec("mkdir -p /testbed && chmod 0777 /testbed")
        if rc != 0:
            raise RuntimeError(f"/testbed probe dir: rc={rc} {out[:200]}")
        self.mirror_note = ("no mirror staged "
                            "(toolathlon has no offline wheel store)")

    def start_driver(self):
        ws = workspace()
        rc, out = self._exec(
            f"( mkdir -p {AENV_GRUN} && cd {ws} && "
            f"AGENTSTATE_MIRROR=/mirror AGENTSTATE_CONDA_ENV=/usr/bin "
            f"nohup python3 /work/replay_driver.py "
            f"/work/annotated.jsonl --workspace {ws} --run-dir {AENV_GRUN} "
            f"--think-cap {self.cfg['think_cap']} "
            f"> {AENV_GRUN}/driver.log 2>&1 < /dev/null ) "
            f"> /dev/null 2>&1 < /dev/null & echo driver-started")
        if "driver-started" not in out:
            raise RuntimeError(f"driver launch failed rc={rc}: {out[:300]}")
