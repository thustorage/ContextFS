#!/usr/bin/env python3
"""adapters_osworld — OSWorld arms for the agent-state harness.

OsworldNullAdapter ("osworld-null"): no state capture — the A0 control row
for OSWorld trajectories. Boots the OSWorld-V2 docker VM, resets to the
task's own config (its setup runs, exactly as at generation time), uploads
replay_driver.py + annotated.jsonl, and runs the driver in-guest as root
(sudo) with --transport file. The atverb/go mailbox is serviced by polling
the guest over the osworld-server HTTP channel.

Runs the REAL GNOME/X session the trajectories were recorded against (not
Xvfb), so gui-step replay fidelity matches replay_check.py's validation
(001: gui 149/149 rc=0, reads 99.7% present).

Config source: benchmarks/osworld-gen/gen-config.json (vm_provider,
client_password, osworld_repo, extra_env, screen sizes). The LLM api_key in
that file is NOT read here — replay needs no model.

Verb semantics: checkpoint/rollback measured as no-ops; fork cannot-express
(same as the container null arm). Unlike harness.default_respond, rollback
verbs ARE answered (nothing restores here — the driver must be released).
"""
import gzip
import hashlib
import io
import json
import os
import subprocess
import sys
import time
from pathlib import Path

import requests

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
OSWGEN = REPO / "benchmarks/osworld-gen"

sys.path.insert(0, str(OSWGEN))
import trace_remote  # noqa: E402  (guest command helpers)

from adapters_git import cumulative_enabled, cumulative_store_root, \
    wait_done_timeout_s  # noqa: E402
from adapters_fc import FIX as FC_FIX, FcAgentvfsAdapter  # noqa: E402
from adapters_agentenv import AgentenvFcAdapter, api as aenv_api, \
    TTL as AENV_TTL, GRUN as AENV_GRUN  # noqa: E402

GUEST_DIR = "/tmp/oswreplay"
POLL_S = 1.0


class OsworldFcAdapter(FcAgentvfsAdapter):
    """osworld-agentvfs-fc: the agentvfs-FC arm on the shared OSWorld desktop pack.

    All 30 tasks ride ONE RAFS pack (fc_fixture_osworld.sh); the guest picks
    the workload via astask=<instance> on the kernel cmdline
    (guest-init-desktop.sh). Desktop RAM is bigger than the CLI envelope
    (AGENTVFS_FC_OSW_MEM_MIB, default 8192 — desktop + apps + prefault).
    The fixture is prebuilt; prepare() must never fall back to the
    per-instance SWE-bench builder, so _fixture_dir points at the shared
    pack (the parent's fc_fixture.sh call then sees boot.rafs present).
    """

    name = "osworld-agentvfs-fc"

    def _fixture_dir(self):
        return FC_FIX / "osworld-desktop"

    def _extra_boot_args(self):
        return f" astask={self.iid}"

    def _mem_size_mib(self):
        return int(os.environ.get("AGENTVFS_FC_OSW_MEM_MIB", "8192"))

    def _build_fixture(self, dax):
        argv = ["bash", str(Path(__file__).parent / "fc_fixture_osworld.sh")]
        if dax:
            argv.append("--dax")
        subprocess.run(argv, check=True)


def log(msg):
    print(f"[osworld-null {time.strftime('%H:%M:%S')}] {msg}", flush=True)


# in-guest desktop bring-up for the AgentENV arm: mounts via raw mount(2)
# (the jammy util-linux EPERM lesson from guest-init-desktop.sh), per-task
# setup state, then dbus -> Xvfb -> openbox. Ran once per cold-created
# sandbox; restored sandboxes resume with the session already live.
OSW_BRINGUP = r"""#!/bin/bash
mkdir -p /work/run
exec > /work/run/bringup.log 2>&1
set -x
TASK=$(cat /work/astask 2>/dev/null || echo 001)
python3 - <<'PYEOF'
import ctypes, ctypes.util, os
libc = ctypes.CDLL(ctypes.util.find_library("c"), use_errno=True)
os.makedirs("/dev/shm", exist_ok=True)
os.makedirs("/run/dbus", exist_ok=True)
for src, tgt, fs in (("proc", "/proc", "proc"), ("sysfs", "/sys", "sysfs"),
                     ("tmpfs", "/dev/shm", "tmpfs")):
    libc.mount(src.encode(), tgt.encode(), fs.encode(), 0, None)
PYEOF
# per-task post-setup state rides the image (envd wedges on big uploads)
if [ -f "/opt/agentstate/setup/${TASK}.tar.gz" ]; then
    tar -xzf "/opt/agentstate/setup/${TASK}.tar.gz" -C / \
        --numeric-owner --sparse
fi
dbus-daemon --system --fork || true
Xvfb :0 -ac -screen 0 1920x1080x24 -nolisten tcp &
for i in $(seq 1 50); do [ -S /tmp/.X11-unix/X0 ] && break; sleep 0.2; done
touch /root/.Xauthority /home/user/.Xauthority
chown user:user /home/user/.Xauthority
python3 - <<'PYEOF'
import os, subprocess, time
def demote():
    os.setgid(1000)
    os.setuid(1000)
subprocess.Popen(["openbox"], env={"DISPLAY": ":0", "HOME": "/home/user"},
                 preexec_fn=demote, stdout=open("/tmp/openbox.log", "wb"),
                 stderr=subprocess.STDOUT)
time.sleep(1)
PYEOF
touch /work/run/bringup-done
"""


class OsworldAgentenvAdapter(AgentenvFcAdapter):
    """osworld-agentenv-fc: the OSWorld desktop workload on the AgentENV
    production arm (FC + overlaybd + envd) — the comparison row against
    osworld-agentvfs-fc (agentvfs) on identical frozen steps.

    Cold-creates from the local-registry import of the desktop rootfs
    (IMAGE below; built by osworld_agentenv_image.sh — first create
    converts OCI -> overlaybd server-side, slow once). Per-task setup
    state (capture_setup_state.py) rides /tmp/setup-state.tar.gz into the
    guest and is extracted by OSW_BRINGUP before the desktop starts. All
    verb machinery (checkpoint/rollback/fork, mailbox, egress fastfail)
    is the parent's, unchanged.
    """

    name = "osworld-agentenv-fc"
    MEM_MB = 8192  # desktop + apps (the osworld-agentvfs-fc default envelope)
    # PROBE stays the parent's /testbed/agentstate-probe.bin: the probe
    # steps write there (annotate.py PROBE_FILE; the driver root-creates
    # /testbed in-guest). Pointing it at /home/user makes every fanout
    # child "mismatch" on a file that never exists (018, 2026-09-05).
    IMAGE = "localhost:5050/osworld-desktop:latest"
    SETUP_STATE = Path("/mnt/disk/agentstate/setup-state")

    def prepare(self):
        # the desktop bring-up hangs intermittently (~1 in 3 sandboxes:
        # empty bringup.log, envd fine otherwise — 018/097/003 all green
        # on the NEXT sandbox). One recreate-and-retry absorbs the flake.
        for attempt in range(2):
            t0 = time.perf_counter()
            sb = aenv_api("POST", "/sandboxes-cold",
                          {"image": self.IMAGE, "timeout": AENV_TTL,
                           # fanout runs 5 desktops at once — shrink per the
                           # osworld-agentvfs-fc precedent (6 GiB x 5 fits)
                           "memoryMB": int(os.environ.get(
                               "AGENTVFS_AENV_OSW_MEM_MB", self.MEM_MB)),
                           "autoPause": False,
                           "allowInternetAccess": False},
                          timeout=3600)  # first use converts the OCI image
            self.sid = sb["sandboxID"]
            self.prepare_s = round(time.perf_counter() - t0, 1)
            self._wait_envd(self.sid)
            self._put("/work/replay_driver.py",
                      Path(self.cfg["driver"]).read_bytes())
            # steps are baked into the image (the 003 annotated.jsonl is
            # 104MB — envd degrades after such puts: later execs return
            # 200/empty and the setsid'd bring-up dies silently). The FC
            # arm reads the same baked file; annotate.py edits must be
            # followed by a pack rebuild AND an image rebuild.
            self._put("/work/astask", self.iid.encode())
            self._put("/work/osw_bringup.sh", OSW_BRINGUP.encode())
            rc, out = self._exec(
                "chmod +x /work/osw_bringup.sh; "
                "pgrep -f '[o]sw_bringup' >/dev/null && echo RUNNING && exit 0; "
                "setsid nohup /work/osw_bringup.sh >/dev/null 2>&1 < /dev/null & "
                "echo LAUNCHED")
            if "LAUNCHED" not in out and "RUNNING" not in out:
                raise RuntimeError(
                    f"bringup launch failed rc={rc}: {out[:300]}")
            if self._wait_bringup(900):
                return
            self._archive_bringup(attempt)
            if attempt == 0:
                aenv_api("DELETE", f"/sandboxes/{self.sid}", timeout=60)
                self.sid = None
        raise TimeoutError("desktop bring-up never finished across 2 "
                           "sandboxes (see run/bringup-*.log)")

    def _wait_bringup(self, budget_s):
        deadline = time.time() + budget_s
        while time.time() < deadline:
            rc, out = self._exec("test -f /work/run/bringup-done && "
                                 "echo READY || echo WAIT", timeout=60)
            if "READY" in out:
                return True
            time.sleep(3)
        return False

    def _archive_bringup(self, attempt):
        """Best-effort forensics from the about-to-die sandbox."""
        try:
            blog = self._get("/work/run/bringup.log").decode(
                errors="replace")
        except Exception:  # noqa: BLE001
            blog = "<bringup.log missing>"
        try:
            rc, ps = self._exec("ps aux | head -15; ls -la /work /work/run",
                                timeout=60)
        except Exception as e:  # noqa: BLE001
            ps = f"<ps exec failed: {e}>"
        (self.run_dir / "run").mkdir(exist_ok=True)
        (self.run_dir / "run" / f"bringup-{attempt}.log").write_text(
            blog + "\n--- ps/ls ---\n" + ps)

    def start_driver(self):
        rc, out = self._exec("pgrep -f '[r]eplay_driver.py' >/dev/null "
                             "&& echo RUNNING || echo START")
        if "RUNNING" in out:
            return
        # the backgrounded group gets its own std redirects — an
        # unredirected subshell holds envd's exec stream open until the
        # driver exits (parent comment, observed hang)
        rc, out = self._exec(
            f"( mkdir -p {AENV_GRUN} && cd /home/user && "
            "DISPLAY=:0 XAUTHORITY=/home/user/.Xauthority HOME=/home/user "
            "PYTHONPATH=/home/user/server/.venv/lib/python3.10/site-packages "
            "AGENTSTATE_CONDA_ENV=/usr/bin nohup python3 "
            f"/work/replay_driver.py "
            f"/opt/agentstate/tasks/steps-{self.iid}-{self.cfg['shape']}.jsonl "
            f"--workspace /home/user --run-dir {AENV_GRUN} "
            f"--think-cap {self.cfg['think_cap']} --gui-mode exec "
            f"> {AENV_GRUN}/driver.log 2>&1 < /dev/null ) "
            "> /dev/null 2>&1 < /dev/null & echo driver-started")
        if "driver-started" not in out:
            raise RuntimeError(f"driver launch failed rc={rc}: {out[:300]}")


class OsworldNullAdapter:
    name = "osworld-null"

    def __init__(self, cfg):
        self.cfg = cfg
        self.run_dir = cfg["run_dir"]
        self.env = None
        self.disk_size_gib = f"{os.environ.get('AGENTVFS_OSWORLD_VOLUME_SIZE_GIB', '64')}G"
        self.osw_cfg = json.loads(
            (OSWGEN / "gen-config.json").read_text())

    # ------------------------------------------------- guest plumbing
    def _bash(self, script, timeout=60):
        error = None
        for attempt in range(3):
            try:
                response = requests.post(
                    self.env.controller.http_server + "/setup/execute",
                    json={"command": ["bash", "-c", script], "shell": False,
                          "timeout": timeout}, timeout=timeout + 30)
                if response.status_code == 200:
                    result = response.json()
                    returncode = result.get("returncode")
                    status = result.get("status")
                    if status not in (None, "success", 0, "0") or returncode not in (None, 0, "0"):
                        error = RuntimeError(
                            f"guest execute returned status={status!r} returncode={returncode!r}: "
                            f"{str(result.get('error', ''))[:400]} {str(result.get('output', ''))[:400]}"
                        )
                        if returncode not in (143, -1, None, "143", "-1"):
                            raise error
                    else:
                        return str(result.get("output", ""))
                else:
                    error = RuntimeError(f"HTTP {response.status_code}: {response.text[:200]}")
            except (requests.RequestException, ValueError) as exception:
                error = exception
            time.sleep(attempt + 1)
        raise RuntimeError(f"guest execute failed: {error}")

    def _upload(self, local_path, guest_path):
        local_path = Path(local_path)
        compressed = None
        expected = None
        if local_path.stat().st_size > 16 * 1024 * 1024:
            compressed = local_path.with_name(f".{local_path.name}.upload.gz")
            digest = hashlib.sha256()
            with local_path.open("rb") as source, gzip.open(compressed, "wb") as target:
                while chunk := source.read(4 * 1024 * 1024):
                    digest.update(chunk)
                    target.write(chunk)
            expected = digest.hexdigest()

        def post(file_data, remote_path):
            response = requests.post(self.env.controller.http_server + "/setup/upload",
                                     data={"file_path": remote_path},
                                     files={"file_data": file_data}, timeout=(10, 600))
            if response.status_code != 200:
                raise RuntimeError(f"upload {local_path}: {response.status_code} "
                                   f"{response.text[:200]}")

        try:
            if compressed:
                compressed_guest = guest_path + ".gz"
                parts = []
                with compressed.open("rb") as source:
                    for index in range(10000):
                        chunk = source.read(8 * 1024 * 1024)
                        if not chunk:
                            break
                        remote_part = f"{compressed_guest}.part-{index:04d}"
                        post(io.BytesIO(chunk), remote_part)
                        parts.append(remote_part)
                    else:
                        raise RuntimeError(f"upload {local_path}: too many chunks")
                joined = " ".join(parts)
                output = self._bash(
                    f"cat {joined} > {compressed_guest} && rm -f {joined} && "
                    f"gzip -df {compressed_guest} && sha256sum {guest_path}", timeout=120)
                if expected not in output.split():
                    raise RuntimeError(f"upload {local_path}: guest SHA-256 mismatch: {output[:200]}")
            else:
                with local_path.open("rb") as source:
                    post(source, guest_path)
        finally:
            if compressed:
                compressed.unlink(missing_ok=True)

    def _guest_file_exists(self, path):
        return "EXISTS" in self._bash(
            f"test -f {path} && echo EXISTS || echo MISSING")

    # ------------------------------------------------- adapter contract
    def _prepare_example(self, example):
        return example

    def _check_rootfs_capacity(self):
        if not self.system_image or not self.env.volume_size:
            return
        output = self._bash("df -BG /")
        root_line = next(line for line in output.splitlines()
                         if line.startswith("/dev/"))
        disk_bytes = int(self._bash("lsblk -b -ndo SIZE /dev/sda").strip())
        self.disk_size_gib = f"{disk_bytes / (1024 ** 3):.1f}G"
        self.rootfs_gib = float(root_line.split()[1].rstrip("G"))
        required_gib = int(self.env.volume_size * 0.9)
        if self.rootfs_gib < required_gib:
            raise RuntimeError(
                f"guest root filesystem {self.rootfs_gib}G is below the "
                f"{required_gib}G required for a {self.env.volume_size}G volume: {output}")

    def prepare(self):
        import generate  # osworld-gen (task loading, env building)

        cfg = dict(self.osw_cfg)
        if os.environ.get("AGENTVFS_OSWORLD_SYSTEM_IMAGE"):
            cfg["path_to_vm"] = os.environ["AGENTVFS_OSWORLD_SYSTEM_IMAGE"]
            cfg["volume_size"] = int(os.environ.get("AGENTVFS_OSWORLD_VOLUME_SIZE_GIB", "62"))
        self.system_image = cfg.get("path_to_vm") or None
        for k, v in (cfg.get("extra_env") or {}).items():
            os.environ[k] = v
        repo = Path(cfg.get("osworld_repo", "../OSWorld-V2"))
        if not repo.is_absolute():
            repo = (OSWGEN / repo).resolve()
        tasks = [t for t in generate.load_tasks(cfg, repo)
                 if t[1] == self.cfg["instance"]]
        if not tasks:
            raise RuntimeError(f"OSWorld task {self.cfg['instance']} not found")
        _domain, _tid, example = tasks[0]
        # docker provider paths are CWD-relative upstream
        os.chdir(str(repo))

        env, _agent = generate.build_env_and_agent(cfg, repo)
        self.env = env
        log(f"reset to task {self.cfg['instance']} (task setup runs)")
        example = self._prepare_example(example)
        self._check_rootfs_capacity()
        env.reset(task_config=example)
        self.volume_size_gib = env.volume_size
        trace_remote.wait_ready(env.controller)

        self._bash(f"rm -rf {GUEST_DIR} && mkdir -p {GUEST_DIR}/run && "
                   f"chmod -R 0777 {GUEST_DIR}")
        self._upload(self.cfg["driver"], f"{GUEST_DIR}/replay_driver.py")
        self._upload(self.run_dir / "annotated.jsonl",
                     f"{GUEST_DIR}/annotated.jsonl")
        # pyautogui must be importable for gui-mode exec
        out = self._bash("python3 -c 'import pyautogui' && echo PYAUTOGUI-OK")
        if "PYAUTOGUI-OK" not in out:
            raise RuntimeError("pyautogui not importable in guest")

    def start_driver(self):
        # detached + idempotent (server kills bash calls at 60s and retries
        # would otherwise spawn duplicate drivers — replay_check finding)
        pw = self.osw_cfg.get("client_password", "")
        cmd = (
            f"pgrep -f '[r]eplay_driver.py' >/dev/null && echo RUNNING && exit 0; "
            # password rides the pipe into sudo -S; ALL other redirects live
            # inside the inner sh -c (a '< /dev/null' on the sudo line would
            # steal its password stdin — v1 bug)
            f"echo {pw!r} | sudo -S sh -c '"
            f"umask 0000; cd {GUEST_DIR}; "
            f"setsid nohup env DISPLAY=:0 XAUTHORITY=/home/user/.Xauthority "
            f"HOME=/home/user "
            f"AGENTSTATE_CONDA_ENV=/usr/bin "
            f"python3 replay_driver.py annotated.jsonl "
            f"--workspace /home/user --run-dir run --transport file "
            f"--think-cap {self.cfg['think_cap']} --gui-mode exec "
            f"> run/driver.log 2>&1 < /dev/null &' && echo STARTED")
        log("driver start: " + self._bash(cmd).strip())

    def verb_events(self, stop):
        """Poll the guest file mailbox over HTTP (consumed on read)."""
        while not stop.is_set():
            out = self._bash(
                f"ls {GUEST_DIR}/run/atverb-*.json 2>/dev/null || true")
            for path in sorted(out.split()):
                body = self._bash(f"cat {path} && rm -f {path}")
                try:
                    yield json.loads(body.splitlines()[0])
                except (json.JSONDecodeError, IndexError):
                    continue
            time.sleep(POLL_S)

    def respond(self, req, ok, extra=None):
        payload = {"ok": ok}
        if extra:
            payload.update(extra)
        blob = json.dumps(payload)
        destination = f"{GUEST_DIR}/run/go-{req['seq']}.json"
        temporary = f"{destination}.tmp"
        acknowledgement = f"AGENTVFS_GO_{req['seq']}_READY"
        output = self._bash(
            f"printf '%s' '{blob}' > {temporary} && mv {temporary} {destination} "
            f"&& printf '{acknowledgement}'"
        )
        if acknowledgement not in output:
            raise RuntimeError(
                f"guest go response seq={req['seq']} was not acknowledged: {output[-400:]}"
            )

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
        return None, None, "no store (osworld control arm)"

    def wait_done(self):
        t0 = time.time()
        while not self._guest_file_exists(f"{GUEST_DIR}/run/steps-log.csv"):
            if time.time() - t0 > wait_done_timeout_s(7200):
                raise TimeoutError("osworld driver never finished")
            time.sleep(5)

    def teardown(self):
        try:
            if self.env is not None:
                self.run_dir.joinpath("run").mkdir(parents=True, exist_ok=True)
                for name in ("run/driver.log", "run/steps-log.csv"):
                    data = self.env.controller.get_file(f"{GUEST_DIR}/{name}")
                    if data:
                        (self.run_dir / "run" / Path(name).name).write_bytes(data)
        finally:
            if self.env is not None:
                self.env.close()
        from adapters_git import collect_coverage_probes
        collect_coverage_probes(self.run_dir)
