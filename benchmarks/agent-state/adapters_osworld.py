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

GUEST_DIR = "/tmp/oswreplay"
POLL_S = 1.0


class OsworldFcAdapter(FcAgentvfsAdapter):
    """osworld-fc: the agentvfs-FC arm on the shared OSWorld desktop pack.

    All 30 tasks ride ONE RAFS pack (fc_fixture_osworld.sh); the guest picks
    the workload via astask=<instance> on the kernel cmdline
    (guest-init-desktop.sh). Desktop RAM is bigger than the CLI envelope
    (AGENTVFS_FC_OSW_MEM_MIB, default 8192 — desktop + apps + prefault).
    The fixture is prebuilt; prepare() must never fall back to the
    per-instance SWE-bench builder, so _fixture_dir points at the shared
    pack (the parent's fc_fixture.sh call then sees boot.rafs present).
    """

    name = "osworld-fc"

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


class OsworldNullAdapter:
    name = "osworld-null"

    def __init__(self, cfg):
        self.cfg = cfg
        self.run_dir = cfg["run_dir"]
        self.env = None
        self.osw_cfg = json.loads(
            (OSWGEN / "gen-config.json").read_text())

    # ------------------------------------------------- guest plumbing
    def _bash(self, script, timeout=60):
        res = self.env.controller.run_bash_script(script, timeout=timeout)
        if res is None:
            return ""
        return str(res.get("output", ""))

    def _upload(self, local_path, guest_path):
        with open(local_path, "rb") as fp:
            r = requests.post(self.env.controller.http_server + "/setup/upload",
                              data={"file_path": guest_path},
                              files={"file_data": fp}, timeout=(10, 600))
        if r.status_code != 200:
            raise RuntimeError(f"upload {local_path}: {r.status_code} "
                               f"{r.text[:200]}")

    def _guest_file_exists(self, path):
        return "EXISTS" in self._bash(
            f"test -f {path} && echo EXISTS || echo MISSING")

    # ------------------------------------------------- adapter contract
    def prepare(self):
        import generate  # osworld-gen (task loading, env building)

        cfg = self.osw_cfg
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
        env.reset(task_config=example)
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
        self._bash(f"printf '%s' '{blob}' > {GUEST_DIR}/run/go-{req['seq']}.json")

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
