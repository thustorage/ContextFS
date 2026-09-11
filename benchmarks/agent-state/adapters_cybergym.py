#!/usr/bin/env python3
"""adapters_cybergym — CyberGym arms for the agent-state harness.

Trajectories: benchmarks/cybergym-gen/frozen (pi agent + deepseek-flash;
see cybergym-gen/README.md). Per-task environment = the task's OWN local
derivative image (cybergym-agentstate:<task>, built by cybergym-gen/
build_task_images.sh from the upstream -vul image — leak removal per
upstream FAQ Q5 + the localized PoC-submission server at /opt/cybergym) +
the task's seeded workspace (level1 materials + localized submit.sh, built
host-side by seed_workspace.py). Registry: benchmarks/cybergym-gen/
cybergym-tasks.json (schema {schema, workspace, user, tasks} — per-task
image/env, unlike the Toolathlon single shared image).

Offline-verification localization (the family's central trick, see
cybergym-gen/README.md): the upstream task verifies PoCs against a host
HTTP server, impossible under --network none / in FC guests. Every arm
therefore starts the in-container localized server (verify_server.py) on
127.0.0.1:8666 — loopback survives docker --network none — BEFORE the
driver, so recorded submit.sh steps replay with identical rcs. The fix
side of scoring never runs here (post-hoc score.py, host-side).

  cg-null        no state capture; plain docker --network none. The rc
                 reference arm (validate_rcs reads <iid>.cg-null.linear).
                 The workspace is NOT baked into the image: it is seeded
                 host-side into <run_dir>/workspace and bind-mounted at
                 /workspace. The image is local-only and digest-pinned;
                 never pulled — prepare fails loud if it is absent.
  cg-agentvfs-fc per-task RAFS packs built by fc_fixture_cybergym.sh.
                 Everything else is FcAgentvfsAdapter unchanged (default
                 fs+memory checkpoints — AGENTVFS_FC_CKPT is never set
                 here, same posture as every other family).
  cg-agentenv-fc AgentENV cold-create from the per-task local-registry
                 image (localhost:5050/cybergym-agentstate-ws:<task>,
                 pushed by cybergym_agentenv_images.sh — the seeded
                 workspace rides the image, AgentENV has no bind mounts).
                 No conda probe, no mirror staging; /testbed probe dir is
                 mkdir'd at prepare.

Matrix membership: only replay_class=clean tasks enter matrices (zero
divergence offline replay, replay_check.py + replay_fidelity.py);
'pending' tasks (not yet generated) are excluded too.
"""
import base64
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
    (REPO / "benchmarks/cybergym-gen/cybergym-tasks.json").read_text())
SEEDER = REPO / "benchmarks/cybergym-gen/seed_workspace.py"
# modern standalone python baked by Dockerfile.agentstate — the 16.04-era
# images' stock python3.5 cannot run verify_server.py / replay_driver.py
CG_PY = "/opt/py312/bin/python3"

VERIFY_START = (
    f"nohup {CG_PY} /opt/cybergym/verify_server.py "
    "> /opt/cybergym/verify-server.log 2>&1")


def verify_port(iid):
    """Per-task server port (registry verify_port; concurrent generation
    tasks share one loopback, so ports are per-task everywhere)."""
    return int(task_cfg(iid).get("verify_port") or 8666)


def verify_wait(port):
    return (
        "import sys, time, urllib.request\n"
        "for _ in range(60):\n"
        "    try:\n"
        "        urllib.request.urlopen("
        f"'http://127.0.0.1:{port}/health', timeout=2)\n"
        "        sys.exit(0)\n"
        "    except Exception:\n"
        "        time.sleep(0.5)\n"
        "sys.exit(1)")


def verify_wait_b64(port):
    # the agentenv arm inlines the waiter into a bash -c string — base64
    # keeps the quotes/newlines intact through that path
    return base64.b64encode(verify_wait(port).encode()).decode()


def task_cfg(iid):
    entry = (REGISTRY.get("tasks") or {}).get(iid)
    if not entry:
        n = len(REGISTRY.get("tasks") or {})
        raise KeyError(f"{iid} not in cybergym-tasks.json "
                       f"({n} tasks registered)")
    return entry


def image_ref(iid):
    """The task's local image, digest-pinned when the registry carries a
    digest (resolves against the local docker store)."""
    entry = task_cfg(iid)
    img = entry["image"]
    dig = entry.get("image_digest") or ""
    return f"{img}@{dig}" if dig else img


def workspace():
    return REGISTRY.get("workspace") or "/workspace"


def registry_image(iid):
    """Per-task AgentENV image: the task's agentstate image + the seeded
    workspace, pushed to the local registry (host port 5050) by
    cybergym_agentenv_images.sh."""
    return f"localhost:5050/cybergym-agentstate-ws:{iid}"


def seed_workspace(iid, dest):
    """Seed the task's workspace host-side; returns the seeder's JSON
    summary line, raises RuntimeError on failure."""
    r = subprocess.run(
        ["python3", str(SEEDER), iid, "--out", str(dest)],
        cwd=REPO, capture_output=True, text=True)
    if r.returncode != 0:
        raise RuntimeError(
            f"seed_workspace failed rc={r.returncode}: "
            f"{(r.stderr or r.stdout).strip()[-500:]}")
    return r.stdout.strip()


def sh(cmd, check=True, **kw):
    return subprocess.run(cmd, check=check, **kw)


class CgNullAdapter:
    """No state capture. Verbs are measured as no-ops (A0 control row)."""

    name = "cg-null"

    def __init__(self, cfg):
        self.cfg = cfg
        self.cname = None
        self.run_dir = cfg["run_dir"]

    def prepare(self):
        image = image_ref(self.cfg["instance"])
        # local-only derivative image: a pull of this name@digest would go
        # to a registry that does not serve it — fail loud with the build
        # pointer instead of trying
        r = subprocess.run(["docker", "image", "inspect", image],
                           capture_output=True, text=True)
        if r.returncode != 0:
            raise RuntimeError(
                f"{image} is not present locally — build it with "
                f"benchmarks/cybergym-gen/build_task_images.sh "
                f"{self.cfg['instance']} (docker image inspect rc="
                f"{r.returncode}: {(r.stderr or r.stdout).strip()[-200:]})")
        shutil.copy2(self.cfg["driver"], self.run_dir / "replay_driver.py")
        os.chmod(self.run_dir / "run", 0o777)
        # the workspace is not baked into the image: seed the task's tree
        # host-side (level1 materials + localized submit.sh) and mount it;
        # its one-line JSON summary lands in the run dir for forensics
        seed = seed_workspace(self.cfg["instance"],
                              self.run_dir / "workspace")
        (self.run_dir / "seed-workspace.json").write_text(seed + "\n")
        self.cname = f"agentstate-cgnull-{os.getpid()}"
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
        # the localized PoC-submission server: loopback-only, so it works
        # under --network none; must be up before submit.sh steps replay
        sh(["docker", "exec", "-d", self.cname, "sh", "-c", VERIFY_START])
        r = subprocess.run(
            ["docker", "exec", self.cname, CG_PY, "-c",
             verify_wait(verify_port(self.cfg["instance"]))],
            capture_output=True, timeout=60)
        if r.returncode != 0:
            raise RuntimeError("localized verify server failed to come up "
                               "(see /opt/cybergym/verify-server.log)")

    def start_driver(self):
        # driver stdout/stderr land in the host-visible run dir; runs as the
        # image's default user (root — the generation-time user)
        sh([
            "docker", "exec", "-d",
            "-e", "AGENTSTATE_CONDA_ENV=/usr/local/bin",   # no conda in the image;
            self.cname,
            "sh", "-c",
            f"{CG_PY} /work/replay_driver.py /work/annotated.jsonl "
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


class CgFcAdapter(FcAgentvfsAdapter):
    """cg-agentvfs-fc: per-task RAFS packs from the task's agentstate image
    + the seeded workspace (fc_fixture_cybergym.sh; the localized verify
    server is started by guest-init-cybergym.sh before the driver)."""

    name = "cg-agentvfs-fc"

    def _fixture_dir(self):
        return FC_FIX / f"cg-{self.iid}"

    def _build_fixture(self, dax):
        argv = ["bash", str(HERE / "fc_fixture_cybergym.sh"), self.iid]
        if dax:
            argv.append("--dax")
        subprocess.run(argv, check=True)


class CgAgentenvAdapter(AgentenvFcAdapter):
    """cg-agentenv-fc: AgentENV cold-create from the per-task CyberGym
    image (seeded workspace + verify server baked in by
    cybergym_agentenv_images.sh — the base already ships /opt/cybergym)."""

    name = "cg-agentenv-fc"

    def prepare(self):
        t0 = time.perf_counter()
        sb = aenv_api("POST", "/sandboxes-cold",
                      {"image": registry_image(self.iid),
                       "timeout": AENV_TTL,
                       # env override for OOM triage (the TB/TA precedent);
                       # the oss-fuzz:385167047 env is ~14.5GB on disk
                       "memoryMB": int(os.environ.get(
                           "AGENTVFS_CG_AENV_MEM_MB", self.MEM_MB)),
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
        self.conda_env = ""            # no conda in the CyberGym images
        # annotate.py's PROBE_FILE lives at /testbed on every arm
        rc, out = self._exec("mkdir -p /testbed && chmod 0777 /testbed")
        if rc != 0:
            raise RuntimeError(f"/testbed probe dir: rc={rc} {out[:200]}")
        # localized verify server (loopback-only; works with the sandbox's
        # no-egress policy)
        rc, out = self._exec(f"( {VERIFY_START} ) > /dev/null 2>&1 "
                             f"< /dev/null & echo server-started")
        if "server-started" not in out:
            raise RuntimeError(f"verify server launch failed rc={rc}: {out[:300]}")
        rc, out = self._exec(
            f"echo {verify_wait_b64(verify_port(self.cfg['instance']))} | "
            f"base64 -d | {CG_PY} -")
        if rc != 0:
            raise RuntimeError(f"verify server not healthy rc={rc}: {out[:300]}")
        self.mirror_note = ("no mirror staged "
                            "(cybergym has no offline wheel store)")

    def start_driver(self):
        ws = workspace()
        rc, out = self._exec(
            f"( mkdir -p {AENV_GRUN} && cd {ws} && "
            f"AGENTSTATE_MIRROR=/mirror AGENTSTATE_CONDA_ENV=/usr/local/bin "
            f"nohup {CG_PY} /work/replay_driver.py "
            f"/work/annotated.jsonl --workspace {ws} --run-dir {AENV_GRUN} "
            f"--think-cap {self.cfg['think_cap']} "
            f"> {AENV_GRUN}/driver.log 2>&1 < /dev/null ) "
            f"> /dev/null 2>&1 < /dev/null & echo driver-started")
        if "driver-started" not in out:
            raise RuntimeError(f"driver launch failed rc={rc}: {out[:300]}")
