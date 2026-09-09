#!/usr/bin/env python3
"""adapters_tb — terminal-bench arms for the agent-state harness.

Trajectories: benchmarks/terminal-bench-gen/frozen (harbor + pi generation,
deepseek-v4-flash; see terminal-bench-gen/README.md). Per-task environment =
the task's digest-pinned prebuilt image (harborframework/terminal-bench:*),
workspace = the recorded pi-session cwd (usually /app), from
benchmarks/terminal-bench-gen/tb-tasks.json.

  tb-null        no state capture; plain docker --network none. The rc
                 reference arm (validate_rcs reads <iid>.tb-null.linear).
                 Differences from NullAdapter: TB image + workspace from the
                 registry, no /mirror mount (no offline wheel store for TB —
                 PIP_FIND_LINKS fast-fails against empty paths, the intended
                 offline behavior for the zero-divergence task set),
                 /work/run chmod 0777 (two TB images run as USER nobody —
                 terminal-bench-gen replay_check.py finding), in-container
                 liveness via host-side `docker top` (minimal TB images lack
                 pgrep). The driver runs as the image's default user, the
                 same user pi ran under at generation.
  tb-agentvfs-fc per-task RAFS packs built by fc_fixture_tb.sh (guest-init
                 = guest-init-tb.sh: workspace from /opt/agentstate/workspace,
                 no conda). Everything else is FcAgentvfsAdapter unchanged.
  tb-agentenv-fc AgentENV cold-create from the TB image ref (the server
                 pulls public Docker Hub refs via regctl, same as the
                 SWE-bench swebench/* images). No conda probe, no mirror
                 staging; /testbed probe dir is mkdir'd at prepare.

Generation-time fidelity note: replay everywhere runs the recorded shell
steps; TB tasks are open-internet by design, so steps that fetched at
generation fast-fail here — the frozen matrix set is the 21 zero-divergence
tasks (terminal-bench-gen/replay_fidelity.py), which have none.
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
    (REPO / "benchmarks/terminal-bench-gen/tb-tasks.json").read_text())


def task_cfg(iid):
    if iid not in REGISTRY:
        raise KeyError(f"{iid} not in tb-tasks.json "
                       f"({len(REGISTRY)} tasks registered)")
    return REGISTRY[iid]


def sh(cmd, check=True, **kw):
    return subprocess.run(cmd, check=check, **kw)


class TbNullAdapter:
    """No state capture. Verbs are measured as no-ops (A0 control row)."""

    name = "tb-null"

    def __init__(self, cfg):
        self.cfg = cfg
        self.cname = None
        self.run_dir = cfg["run_dir"]

    def prepare(self):
        image = task_cfg(self.cfg["instance"])["image"]
        if subprocess.run(["docker", "image", "inspect", image],
                          capture_output=True).returncode != 0:
            sh(["docker", "pull", image])
        shutil.copy2(self.cfg["driver"], self.run_dir / "replay_driver.py")
        # non-root images (USER nobody) must write logs into /work/run
        os.chmod(self.run_dir / "run", 0o777)
        self.cname = f"agentstate-tbnull-{os.getpid()}"
        sh([
            "docker", "run", "-d", "--name", self.cname,
            "--network", "none",                       # replay is network-off
            "-v", f"{self.run_dir}:/work",
            image, "sleep", "infinity",
        ])
        # annotate.py's PROBE_FILE lives at /testbed on every arm; create as
        # root so a non-root default user can write it
        sh(["docker", "exec", "-u", "0", self.cname,
            "sh", "-c", "mkdir -p /testbed && chmod 0777 /testbed"])

    def start_driver(self):
        ws = task_cfg(self.cfg["instance"])["workspace"]
        # driver stdout/stderr land in the host-visible run dir; runs as the
        # image's default user (generation fidelity)
        sh([
            "docker", "exec", "-d",
            "-e", "AGENTSTATE_CONDA_ENV=/usr/bin",   # no conda in TB images
            self.cname,
            "sh", "-c",
            f"python3 /work/replay_driver.py /work/annotated.jsonl "
            f"--workspace {ws} --run-dir /work/run "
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
        # host-side process check: minimal TB images lack pgrep; plain
        # `docker top` only (field-restricted ps output is rejected by this
        # docker — "Couldn't find PID field in ps output")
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


class TbFcAdapter(FcAgentvfsAdapter):
    """tb-agentvfs-fc: per-task RAFS packs from the terminal-bench prebuilt
    images (fc_fixture_tb.sh; guest-init-tb.sh inside)."""

    name = "tb-agentvfs-fc"

    def _fixture_dir(self):
        return FC_FIX / f"tb-{self.iid}"

    def _build_fixture(self, dax):
        argv = ["bash", str(HERE / "fc_fixture_tb.sh"), self.iid]
        if dax:
            argv.append("--dax")
        subprocess.run(argv, check=True)


class TbAgentenvAdapter(AgentenvFcAdapter):
    """tb-agentenv-fc: AgentENV cold-create from the terminal-bench image."""

    name = "tb-agentenv-fc"

    def prepare(self):
        t0 = time.perf_counter()
        sb = aenv_api("POST", "/sandboxes-cold",
                      {"image": task_cfg(self.iid)["image"],
                       "timeout": AENV_TTL,
                       # env override for OOM triage; per-task envelopes were
                       # needed for RAM-heavy tasks (envd+overlaybd baseline
                       # overhead on top of the 4 GiB matrix envelope)
                       "memoryMB": int(os.environ.get(
                           "AGENTVFS_TB_AENV_MEM_MB", self.MEM_MB)),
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
        self.conda_env = ""            # no conda in TB images
        # annotate.py's PROBE_FILE lives at /testbed on every arm
        rc, out = self._exec("mkdir -p /testbed && chmod 0777 /testbed")
        if rc != 0:
            raise RuntimeError(f"/testbed probe dir: rc={rc} {out[:200]}")
        self.mirror_note = "no mirror staged (TB has no offline wheel store)"

    def start_driver(self):
        ws = task_cfg(self.iid)["workspace"]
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
