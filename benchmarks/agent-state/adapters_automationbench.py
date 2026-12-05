#!/usr/bin/env python3
"""adapters_automationbench — AutomationBench arms for the agent-state
harness.

The 6th benchmark family and the first HEAP-STATE workload: the whole
simulated SaaS environment is one in-process pydantic WorldState mutated
by the ab_playback helper's heap (no servers, no DB, no files — replay
steps are {"kind":"toolcall"} dispatched by replay_driver.step_toolcall
over JSONL). checkpoint/fork/rollback therefore exercise the VM
memory-snapshot path (agentvfs-fc memsnap) with a ~250 MB live python
heap as the payload; the fs is nothing but the driver, the helper, and
annotate.py's probe files.

Trajectories: benchmarks/automationbench-gen/frozen (upstream auto-bench
runner + the configured model, toolset=limited_zapier; see
automationbench-gen/README.md). Per-task environment = ONE shared local
fixture image (automationbench-agentstate:20260910, built by
automationbench-gen/Dockerfile.agentstate: python:3.13-slim + uv +
uv-synced AutomationBench deps — replay is network-off) + the task's
def JSON. Registry: benchmarks/automationbench-gen/
automationbench-tasks.json (schema {schema, image, image_digest,
workspace, user, env, tasks}); task defs live in
automationbench-gen/tasks/<task>.json (post-noise initial_state +
assertions + granted tools).

  ab-null        no state capture; plain docker --network none. The rc
                 reference arm (validate_rcs reads <iid>.ab-null.linear).
                 The task def is staged into the mounted run dir (no
                 fixture bake on this arm) and named by
                 AGENTSTATE_AB_TASK; the image is local-only and
                 digest-pinned, never pulled — prepare fails loud if it
                 is absent.
  ab-agentvfs-fc per-task RAFS packs built by
                 fc_fixture_automationbench.sh (task def + ab_playback.py
                 + steps baked under /opt/agentstate). Everything else is
                 FcAgentvfsAdapter unchanged — NOTE: AGENTVFS_FC_CKPT is
                 left at its default fs+memory checkpoint; the heap-state
                 capture is the whole point of this family.
  ab-agentenv-fc AgentENV cold-create from the ONE shared local-registry
                 image (localhost:5050/automationbench-ab:<tag>, pushed by
                 automationbench_agentenv_images.sh — no per-task images:
                 the per-task content is a KB-scale task def uploaded via
                 envd, unlike Toolathlon's baked workspaces). No conda
                 probe, no mirror staging; /testbed probe dir is mkdir'd
                 at prepare.

Matrix membership: all 30 registry tasks are replay_class=clean once
replay_check.py passes them (deterministic world ⇒ identical eval on
every arm; the trailing __ab_eval__ step's rc is the strict pass/fail).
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
    (REPO / "benchmarks/automationbench-gen/automationbench-tasks.json"
     ).read_text())
TASK_DEFS = REPO / "benchmarks/automationbench-gen" / "tasks"


def task_cfg(iid):
    entry = (REGISTRY.get("tasks") or {}).get(iid)
    if not entry:
        n = len(REGISTRY.get("tasks") or {})
        raise KeyError(f"{iid} not in automationbench-tasks.json "
                       f"({n} tasks registered)")
    return entry


def task_def_path(iid):
    p = TASK_DEFS / f"{iid}.json"
    if not p.exists():
        raise FileNotFoundError(
            f"task def missing: {p} — run benchmarks/automationbench-gen/"
            f"build_registry.py")
    return p


def image_ref():
    """The one shared image, digest-pinned when the registry carries a
    digest (resolves against the local docker store)."""
    img = REGISTRY["image"]
    dig = REGISTRY.get("image_digest") or ""
    return f"{img}@{dig}" if dig else img


def workspace():
    return REGISTRY.get("workspace") or "/workspace"


def ab_python():
    # the registry env names the fixture venv interpreter (automationbench
    # needs py3.13 + deps; the driver stays stdlib system python)
    return (REGISTRY.get("env") or {}).get(
        "AGENTSTATE_AB_PYTHON", "/opt/automationbench/.venv/bin/python")


def registry_image():
    """The shared AgentENV image in the local registry (host port 5050),
    pushed by automationbench_agentenv_images.sh under the fixture
    image's tag."""
    tag = REGISTRY["image"].rsplit(":", 1)[-1]
    return f"localhost:5050/automationbench-ab:{tag}"


def sh(cmd, check=True, **kw):
    return subprocess.run(cmd, check=check, **kw)


class AbNullAdapter:
    """No state capture. Verbs are measured as no-ops (A0 control row)."""

    name = "ab-null"

    def __init__(self, cfg):
        self.cfg = cfg
        self.cname = None
        self.run_dir = cfg["run_dir"]

    def prepare(self):
        image = image_ref()
        # local-only fixture image: a pull of this name@digest would go to
        # a registry that does not serve it — fail loud with the build
        # pointer instead of trying
        r = subprocess.run(["docker", "image", "inspect", image],
                           capture_output=True, text=True)
        if r.returncode != 0:
            raise RuntimeError(
                f"{image} is not present locally — build it from "
                f"benchmarks/automationbench-gen/Dockerfile.agentstate "
                f"(docker image inspect rc={r.returncode}: "
                f"{(r.stderr or r.stdout).strip()[-200:]})")
        shutil.copy2(self.cfg["driver"], self.run_dir / "replay_driver.py")
        os.chmod(self.run_dir / "run", 0o777)
        # the task def rides the mounted run dir (the null arm has no
        # fixture bake): /work/ab-tasks/<iid>.json + the helper, named by
        # the AGENTSTATE_AB_* env at driver start
        ab_dir = self.run_dir / "ab-tasks"
        ab_dir.mkdir(parents=True, exist_ok=True)
        shutil.copy2(task_def_path(self.cfg["instance"]),
                     ab_dir / f"{self.cfg['instance']}.json")
        shutil.copy2(REPO / "benchmarks/automationbench-gen/ab_playback.py",
                     self.run_dir / "ab_playback.py")
        self.cname = f"agentstate-abnull-{os.getpid()}"
        sh([
            "docker", "run", "-d", "--name", self.cname,
            "--network", "none",                    # replay is network-off
            "--entrypoint", "",                     # our cmd, not the base's
            "-v", f"{self.run_dir}:/work",
            image, "sleep", "infinity",
        ])
        # annotate.py's PROBE_FILE lives at /testbed on every arm; create as
        # root so a non-root default user could still write it
        sh(["docker", "exec", "-u", "0", self.cname,
            "sh", "-c", "mkdir -p /testbed && chmod 0777 /testbed"])

    def start_driver(self):
        # driver stdout/stderr land in the host-visible run dir; runs as the
        # image's default user (root). AGENTSTATE_AB_* points the driver's
        # toolcall steps at the staged helper + task def + the venv python.
        sh([
            "docker", "exec", "-d",
            "-e", "AGENTSTATE_CONDA_ENV=/usr/bin",   # no conda in the image
            "-e", f"AGENTSTATE_AB_TASK={self.cfg['instance']}",
            "-e", "AGENTSTATE_AB_TASKS_DIR=/work/ab-tasks",
            "-e", "AGENTSTATE_AB_HELPER=/work/ab_playback.py",
            "-e", f"AGENTSTATE_AB_PYTHON={ab_python()}",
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


class AbFcAdapter(FcAgentvfsAdapter):
    """ab-agentvfs-fc: per-task RAFS packs from the shared AutomationBench
    fixture image (fc_fixture_automationbench.sh bakes the task def +
    ab_playback.py + steps). The default fs+memory checkpoint is KEPT —
    the heap-state capture is the family's whole point."""

    name = "ab-agentvfs-fc"

    def prepare(self):
        boot = self._fixture_dir() / ("boot-dax.rafs" if self._dax() else "boot.rafs")
        sources = [
            HERE / "replay_driver.py", HERE / "guest-init-automationbench.sh",
            HERE / "annotate.py", HERE / "rbapply.c",
            REPO / "benchmarks/automationbench-gen/ab_playback.py",
            task_def_path(self.iid),
            REPO / "benchmarks/automationbench-gen/frozen" / f"{self.iid}.steps.jsonl",
        ]
        expected = subprocess.check_output(["sha256sum", *map(str, sources)], text=True)
        try:
            actual = (boot.parent / ".input-sha256").read_text()
        except OSError:
            actual = None
        if not boot.exists() or boot.stat().st_size == 0 or actual != expected:
            self._build_fixture(self._dax())
        super().prepare()

    def _fixture_dir(self):
        return FC_FIX / f"ab-{self.iid}"

    def _build_fixture(self, dax):
        argv = ["bash", str(HERE / "fc_fixture_automationbench.sh"), self.iid]
        if dax:
            argv.append("--dax")
        subprocess.run(argv, check=True)


class AbAgentenvAdapter(AgentenvFcAdapter):
    """ab-agentenv-fc: AgentENV cold-create from the ONE shared
    AutomationBench registry image (automationbench_agentenv_images.sh);
    the per-task def JSON is uploaded via envd — no per-task images, unlike
    the Toolathlon arm whose workspaces had to ride the image."""

    name = "ab-agentenv-fc"

    def prepare(self):
        t0 = time.perf_counter()
        requested_memory_mb = int(os.environ.get(
            "AGENTVFS_AB_AENV_MEM_MB", self.MEM_MB))
        sb = aenv_api("POST", "/sandboxes-cold",
                      {"image": registry_image(),
                       "timeout": AENV_TTL,
                       # heap payload is the ~250MB helper heap + guest
                       # basics; the class default covers it (env override
                       # for triage, the TB/TA precedent)
                       "memoryMB": requested_memory_mb,
                       "autoPause": False,
                       "allowInternetAccess": False},  # replay is network-off
                      timeout=3600)  # first use converts the OCI image
        self.sid = sb["sandboxID"]
        self.envd_token = sb.get("envdAccessToken")
        self.prepare_s = round(time.perf_counter() - t0, 1)
        self._wait_envd(self.sid)
        rc, out = self._exec("awk '/^MemTotal:/{print $2}' /proc/meminfo")
        if rc != 0:
            raise RuntimeError(f"guest memory probe failed: rc={rc} {out[:200]}")
        guest_memory = {
            "requested_memory_mb": requested_memory_mb,
            "mem_total_kib": int(out.strip()),
            "sandbox_id": self.sid,
            "source": "/proc/meminfo",
        }
        (self.run_dir / "run").mkdir(parents=True, exist_ok=True)
        (self.run_dir / "run" / "guest-memory.json").write_text(
            json.dumps(guest_memory, indent=2) + "\n")
        if requested_memory_mb == 4096 and guest_memory["mem_total_kib"] < 3_500_000:
            raise RuntimeError(f"unexpectedly small 4-GiB guest: {guest_memory}")
        self._put("/work/replay_driver.py",
                  Path(self.cfg["driver"]).read_bytes())
        self._put("/work/annotated.jsonl",
                  (self.run_dir / "annotated.jsonl").read_bytes())
        # per-task heap-state content: the task def + the helper (a few KB
        # — fine over envd, unlike the osworld 104MB steps case)
        self._put("/work/ab_playback.py",
                  (REPO / "benchmarks/automationbench-gen/ab_playback.py"
                   ).read_bytes())
        self._put(f"/work/ab-tasks/{self.iid}.json",
                  task_def_path(self.iid).read_bytes())
        self.conda_env = ""            # no conda in the fixture image
        # annotate.py's PROBE_FILE lives at /testbed on every arm
        rc, out = self._exec("mkdir -p /testbed && chmod 0777 /testbed")
        if rc != 0:
            raise RuntimeError(f"/testbed probe dir: rc={rc} {out[:200]}")
        self.mirror_note = ("no mirror staged "
                            "(automationbench is preinstalled in the image)")

    def start_driver(self):
        ws = workspace()
        rc, out = self._exec(
            f"( mkdir -p {AENV_GRUN} && cd {ws} && "
            f"AGENTSTATE_MIRROR=/mirror AGENTSTATE_CONDA_ENV=/usr/bin "
            f"AGENTSTATE_AB_TASK={self.iid} "
            f"AGENTSTATE_AB_TASKS_DIR=/work/ab-tasks "
            f"AGENTSTATE_AB_HELPER=/work/ab_playback.py "
            f"AGENTSTATE_AB_PYTHON={ab_python()} "
            f"nohup python3 /work/replay_driver.py "
            f"/work/annotated.jsonl --workspace {ws} --run-dir {AENV_GRUN} "
            f"--think-cap {self.cfg['think_cap']} "
            f"> {AENV_GRUN}/driver.log 2>&1 < /dev/null ) "
            f"> /dev/null 2>&1 < /dev/null & echo driver-started")
        if "driver-started" not in out:
            raise RuntimeError(f"driver launch failed rc={rc}: {out[:300]}")
