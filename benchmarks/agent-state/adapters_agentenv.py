# SPDX-License-Identifier: Apache-2.0
"""agentenv-FC baseline adapter — AgentENV production VM fork (spec R2).

Per cell: one AgentENV sandbox (Firecracker + overlaybd + envd; server selected
by AGENTVFS_AENV_SERVER) cold-created from the
instance's SWE-bench OCI image. The replay driver runs in-guest with the
file transport (atverb/go mailbox in /work/run); the host services it by
polling envd's process.Start over HTTP, and moves files over envd's
POST/GET /files through the server proxy.

  checkpoint k: POST /sandboxes/{id}/snapshots — the server pauses the VM,
                seals the overlaybd upper layer, packages a diff memory
                snapshot, and resumes (Running -> Snapshotting -> Running).
                The snapshotID persists beyond the sandbox's lifetime.
                Memory and disk are captured at one pause (block-level
                COW — no file-granular restore; that is the finding).
  rollback k:   AgentENV has no rollback verb: DELETE the sandbox and
                POST /sandboxes {templateID: snapshotID} — a fresh sandbox
                resumed from checkpoint k's memory+disk state. The driver
                is parked at checkpoint k's go-wait; the adapter flushes
                the resurrected atverb-<seq_k>.json and posts
                go-<seq_k>.json with resume_step.
  fork N:       POST /sandboxes/{id}/fork {count: N} — the live sandbox is
                snapshotted in place (keeps running) and N children resume
                from that memory+disk state. Children are parked at the
                fork verb's go-wait; each gets go-<seq_f> with resume_step
                + fork_len. The fork-instant probe is checked before suffix
                execution (the suffix may overwrite it). The verb blocks
                until every child has replayed the suffix (agentvfs-fc
                semantics: latency = children booted + suffix done), then
                records the children's writable uppers (host-side walk of
                firecracker-work/agentenv-fc-*/overlaybd/upper.*) and
                deletes them (post_verb).

TTL gotcha: sandboxes expire (timeout); every create/fork here sets 3600s
and autoPause=false so cells don't die mid-run.
"""
import base64
import http.client
import json
import os
import re
import subprocess
import time
import urllib.request
import urllib.error
from pathlib import Path

from adapters_git import cumulative_enabled, du_bytes, wait_done_timeout_s

REPO = Path(__file__).resolve().parents[2]
# RELEASE is the record binary since the 2026-08-24 SWE-bench re-test
# config: AgentENV v0.1.3 (7f4a9b9 — KVM dirty tracking default-on, the
# 07933a6-era numbers are a different baseline on both axes, §1). Environment
# overrides allow isolated servers and stores without editing the adapter.
AENV = os.environ.get(
    "AGENTVFS_AENV_CLI", str(REPO / "thirdparty/AgentENV/target/release/aenv"))
SERVER = os.environ.get("AGENTVFS_AENV_SERVER", "http://localhost:8000")
API_KEY = os.environ.get("AENV_API_KEY", "agentstate-swe-bench-retest-2026")
TTL = 3600          # sandbox lifetime, seconds (generous on purpose)
GRUN = "/work/run"  # in-guest run dir (file-transport mailbox)
# host-side snapshot store (A4): the API's diskSizeMB is the 64 GiB virtual
# disk, not the snapshot delta, so checkpoint store cost is du'd here
AENV_HOME = Path(os.environ.get("AENV_HOME_PATH", "/mnt/disk/agentenv/home"))
SNAP_STORES = [AENV_HOME / "snapshot-store", AENV_HOME / "snapshot-local-cache"]

# Post-restore egress quirk (gate14 v5 cause E): a sandbox resumed from a
# snapshot lands in a fresh netns whose outbound packets are silently DROPPED,
# where the cold-created sandbox got a REJECT — replayed curl steps then burn
# their full `timeout 60` (or curl's ~300s connect default when unwrapped) per
# rollback, which is what blew the 900s reset cells on the heavy instances.
# The SWE guests ship no iptables/nft/ip binaries, so fast-fail is restored
# over rtnetlink from python: add routes for the paths that must stay alive
# (10.12/16 = veth_cidr, envd's peer pool — verified per-restore via
# /proc/net/tcp6; 10.11/16 = host_interaction_cidr; /32 per nameserver from
# /etc/resolv.conf — DNS keeps working so curls fail rc=7 exactly like the
# cold lineage, keeping lineage rc-validation clean) via the link gateway,
# then delete the default route. Result: internet connects fail in ms (rc=7
# ENETUNREACH) while the envd control channel, DNS, and loopback keep
# working. Verified live 2026-08-10 (repro E): timeout-60 curl went 60.08s ->
# 0.05s post-restore; aenv exec, envd /files, and 127.0.0.1 servers unaffected.
EGRESS_FASTFAIL = r"""python3 - <<'PYEOF'
import re, socket, struct
RTM_NEWROUTE, RTM_DELROUTE = 24, 25
REQ = 1 | 4 | 0x400          # NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE
RTA_DST, RTA_OIF, RTA_GATEWAY = 1, 4, 5

def rta(t, p):
    l = 4 + len(p)
    return struct.pack("HH", l, t) + p + b"\0" * ((-l) % 4)

def xact(op, payload):
    s = socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, socket.NETLINK_ROUTE)
    s.bind((0, 0))
    s.send(struct.pack("IHHII", 16 + len(payload), op, REQ, 1, 0) + payload)
    r = s.recv(65535)
    s.close()
    return struct.unpack("i", r[16:20])[0]

def routes():
    return [l.split() for l in open("/proc/net/route").read().splitlines()[1:]]

ns = [socket.inet_aton(m) for m in
      re.findall(r"(?m)^\s*nameserver\s+([0-9.]+)", open("/etc/resolv.conf").read())]
keep = [(bytes([10, 12, 0, 0]), 16), (bytes([10, 11, 0, 0]), 16)] + \
       [(b, 32) for b in ns]
for f in routes():
    if f[1] != "00000000":
        continue
    gw = bytes.fromhex(f[2])[::-1]
    ifi = struct.pack("I", int(open("/sys/class/net/%s/ifindex" % f[0]).read()))
    for net, plen in keep:
        rtm = struct.pack("BBBBBBBBI", socket.AF_INET, plen, 0, 0, 254, 4, 0, 1, 0)
        e = xact(RTM_NEWROUTE,
                 rtm + rta(RTA_DST, net) + rta(RTA_GATEWAY, gw) + rta(RTA_OIF, ifi))
        assert e in (0, -17), ("addroute", e)      # -EEXIST: re-applied
    rtm = struct.pack("BBBBBBBBI", socket.AF_INET, 0, 0, 0, 254, 3, 0, 1, 0)
    e = xact(RTM_DELROUTE, rtm + rta(RTA_OIF, ifi) + rta(RTA_GATEWAY, gw))
    assert e in (0, -3), ("delroute", e)           # -ESRCH: already gone
assert all(f[1] != "00000000" for f in routes()), "default route still present"
try:
    socket.create_connection(("1.1.1.1", 443), 3).close()
    raise SystemExit("probe connected — egress not closed")
except OSError as e:
    # ENETUNREACH expected; EHOSTUNREACH/EACCES equally fast. A blackhole
    # raises socket.timeout (errno None) -> assertion -> nonzero exit.
    assert e.errno in (101, 113, 13), e
print("egress-fastfail-ok")
PYEOF"""


def snap_store_bytes():
    total = 0
    seen = set()
    for root in SNAP_STORES:
        if not root.exists():
            continue
        for directory, dirnames, filenames in os.walk(root):
            for name in dirnames + filenames:
                path = Path(directory) / name
                try:
                    stat = path.lstat()
                except FileNotFoundError:
                    continue
                key = (stat.st_dev, stat.st_ino)
                if key not in seen:
                    seen.add(key)
                    total += stat.st_size
    return total


def image_name(iid, arch="x86_64"):
    return f"swebench/sweb.eval.{arch}.{iid.lower().replace('__', '_1776_')}:latest"


def urlopen_connect_retry(request, timeout):
    for attempt in range(8):
        try:
            return urllib.request.urlopen(request, timeout=timeout)
        except urllib.error.URLError as error:
            if not isinstance(error.reason, ConnectionRefusedError) or attempt == 7:
                raise
            delay = min(0.25 * (2 ** attempt), 2.0)
            print(f"AgentENV connection refused at {request.full_url}; "
                  f"retry {attempt + 1}/7 in {delay:.2f}s", flush=True)
            time.sleep(delay)


def api(method, path, body=None, timeout=900):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(
        SERVER + path, data=data, method=method,
        headers={"X-API-Key": API_KEY, "Content-Type": "application/json"})
    try:
        with urlopen_connect_retry(req, timeout) as r:
            raw = r.read().decode()
    except urllib.error.HTTPError as e:
        raise RuntimeError(f"{method} {path} -> {e.code}: "
                           f"{e.read().decode()[:400]}")
    return json.loads(raw) if raw.strip() else {}


class AgentenvFcAdapter:
    name = "agentenv-fc"
    # envelope: 4 GiB on every arm (owner decision 2026-08-10, matrix.json
    # "envelope" amendment — 2048 in the v5 run); OSWorld desktop overrides
    MEM_MB = 4096
    PROBE = "/testbed/agentstate-probe.bin"

    def __init__(self, cfg):
        self.cfg = cfg
        self.iid = cfg["instance"]
        self.run_dir = cfg["run_dir"]
        self.sid = None
        self.driver_error = None
        self.envd_token = None
        self.child_envd_tokens = {}
        self.ckpt_snap = {}
        self.ckpt_seq = {}
        self.last_ckpt = None
        self.snapshots = []      # snapshot IDs to delete at teardown
        self.children = []       # every fork child ID, for teardown
        self.detail = []

    # ---------------------------------------------------------- helpers
    def _exec(self, script, sid=None, timeout=180):
        payload = json.dumps({
            "process": {"cmd": "bash", "args": ["-c", script], "envs": {}},
            "stdin": False,
        }).encode()
        body = b"\x00" + len(payload).to_bytes(4, "big") + payload
        request = urllib.request.Request(
            f"{SERVER}/process.Process/Start", data=body, method="POST",
            headers={**self._file_headers(sid),
                     "Connect-Protocol-Version": "1",
                     "Content-Type": "application/connect+json",
                     "Connection": "close"})
        stdout = []
        stderr = []
        exit_code = None
        try:
            with urlopen_connect_retry(request, timeout) as response:
                while exit_code is None:
                    header = response.read(5)
                    if len(header) != 5:
                        break
                    length = int.from_bytes(header[1:5], "big")
                    frame = response.read(length)
                    if len(frame) != length:
                        return 255, "truncated envd process event"
                    if header[0] & 2:
                        continue
                    event = json.loads(frame).get("event", {})
                    data = event.get("data", {})
                    for stream, chunks in (("stdout", stdout), ("stderr", stderr)):
                        if stream in data:
                            chunks.append(base64.b64decode(data[stream]))
                    if "end" in event:
                        end = event["end"]
                        exit_code = end.get("exitCode", end.get("exit_code"))
                        if exit_code is None:
                            status = end.get("status", "")
                            if status.startswith("exit status "):
                                exit_code = int(status.rsplit(" ", 1)[1])
                            else:
                                exit_code = 0 if end.get("exited") and not end.get("error") else 1
                        exit_code = int(exit_code)
        except (urllib.error.URLError, TimeoutError, OSError,
                http.client.HTTPException, ValueError) as error:
            return 255, str(error)
        if exit_code is None:
            return 255, "envd process stream ended without an exit event"
        output = b"".join(stdout).decode(errors="replace")
        if exit_code != 0:
            output += b"".join(stderr).decode(errors="replace")
        return exit_code, output

    def _wait_envd(self, sid, timeout=300):
        """Poll until envd answers an exec (post-boot / post-resume)."""
        deadline = time.time() + timeout
        last_error = None
        while time.time() < deadline:
            try:
                rc, out = self._exec("true", sid=sid, timeout=30)
                if rc == 0:
                    return
                last_error = out
            except Exception as error:  # noqa: BLE001 — readiness is bounded below
                last_error = error
            time.sleep(1)
        detail = f": {last_error}" if last_error is not None else ""
        raise TimeoutError(f"envd never ready on {sid}{detail}")

    def _file_headers(self, sid=None):
        sandbox_id = sid or self.sid
        token = (self.envd_token if sandbox_id == self.sid
                 else self.child_envd_tokens.get(sandbox_id))
        headers = {"X-API-Key": API_KEY,
                   "x-agentenv-sandbox-id": sandbox_id,
                   "x-agentenv-target-port": "49983"}
        if token:
            headers["X-Access-Token"] = token
        return headers

    def _put(self, guest_path, content: bytes, sid=None, timeout=300):
        """Upload a file via envd's POST /files through the server proxy
        (aenv exec has no stdin). envd creates the parent dirs."""
        req = urllib.request.Request(
            f"{SERVER}/files?path={guest_path}", data=content, method="POST",
            headers={**self._file_headers(sid),
                     "Content-Type": "application/octet-stream"})
        with urlopen_connect_retry(req, timeout) as r:
            if r.status != 200:
                raise RuntimeError(f"upload {guest_path} -> {r.status}")

    PUT_CHUNK = 8 << 20  # 8 MiB — bigger single POST /files bodies wedge
                         # envd (097: 130MB put -> 200, then 502 on every
                         # later call; repro: debug_aenv_upload.py)

    def _put_chunked(self, local_path, guest_path, sid=None):
        """Ship a large file as PUT_CHUNK parts + in-guest concat, with a
        post-concat size check (the wedge is silent — a 200 with empty
        follow-up execs)."""
        size = Path(local_path).stat().st_size
        n = max(1, -(-size // self.PUT_CHUNK))
        prefix = guest_path + ".part."
        with open(local_path, "rb") as fh:
            for i in range(n):
                self._put(f"{prefix}{i:04d}", fh.read(self.PUT_CHUNK),
                          sid=sid)
        rc, out = self._exec(
            f"cat {prefix}* > {guest_path} && rm -f {prefix}* "
            f"&& stat -c %s {guest_path}", sid=sid)
        got = int(out.strip() or -1)
        if rc != 0 or got != size:
            raise RuntimeError(f"chunked put {guest_path}: {got}/{size}")

    def _get(self, guest_path, sid=None):
        req = urllib.request.Request(
            f"{SERVER}/files?path={guest_path}",
            headers=self._file_headers(sid))
        with urlopen_connect_retry(req, 300) as r:
            return r.read()

    def _post_go(self, seq, payload, sid=None):
        """Write go-<seq>.json in the guest; tmp + rename so the driver's
        poll never reads a partial file."""
        self._put(f"{GRUN}/.go-{seq}.tmp", json.dumps(payload).encode(), sid=sid)
        self._exec(f"mv {GRUN}/.go-{seq}.tmp {GRUN}/go-{seq}.json", sid=sid)

    def _restore_egress_fastfail(self, sid):
        """One exec (~0.1s) restoring cold-boot fast-fail egress on a
        resumed sandbox — see the EGRESS_FASTFAIL comment. Raises on
        failure (caller marks the verb row failed, loud)."""
        rc, out = self._exec(EGRESS_FASTFAIL, sid=sid, timeout=60)
        if rc != 0 or "egress-fastfail-ok" not in out:
            raise RuntimeError(f"egress fastfail rc={rc}: {out.strip()[:200]}")

    # ---------------------------------------------------------- harness API
    def prepare(self):
        t0 = time.perf_counter()
        sb = api("POST", "/sandboxes-cold",
                 {"image": image_name(self.iid), "timeout": TTL,
                  "memoryMB": self.MEM_MB, "autoPause": False,
                  "allowInternetAccess": False},   # replay is network-off
                 timeout=3600)                     # first use converts the OCI image
        self.sid = sb["sandboxID"]
        self.envd_token = sb.get("envdAccessToken")
        self.prepare_s = round(time.perf_counter() - t0, 1)
        self._wait_envd(self.sid)
        self._put("/work/replay_driver.py", Path(self.cfg["driver"]).read_bytes())
        self._put("/work/annotated.jsonl",
                  (self.run_dir / "annotated.jsonl").read_bytes())
        # conda env the driver prepends to PATH (its default matches
        # SWE-bench's testbed env; probe in case the image differs)
        rc, out = self._exec("ls -d /opt/miniconda3/envs/*/bin 2>/dev/null | head -1")
        self.conda_env = out.strip() if rc == 0 and out.strip() else ""
        self._stage_mirror()

    def _stage_mirror(self):
        """The replay sets PIP_NO_INDEX/PIP_FIND_LINKS=/mirror; with no
        host mounts on this substrate the wheels go in over envd's file
        API (skipped when the image already satisfies the installs)."""
        probe = (self.conda_env + "/python3") if self.conda_env else "python3"
        rc, _ = self._exec(f"{probe} -c 'import numpy, mock'")
        if rc == 0:
            self.mirror_note = "installs preinstalled in image; mirror not staged"
            return
        n = 0
        for d in ("py3", "py36"):
            for w in sorted((Path(self.cfg["mirror"]) / f"wheels/{d}").glob("*.whl")):
                self._put(f"/mirror/wheels/{d}/{w.name}", w.read_bytes())
                n += 1
        self.mirror_note = f"staged {n} wheels over envd /files"

    def start_driver(self):
        conda = f"AGENTSTATE_CONDA_ENV={self.conda_env}" if self.conda_env else ""
        # the backgrounded group needs its own std redirected too — an
        # unredirected subshell holds envd's exec stream open until the
        # driver exits (observed: exec hangs for the whole replay)
        rc, out = self._exec(
            f"( mkdir -p {GRUN} && cd /testbed && "
            f"AGENTSTATE_MIRROR=/mirror {conda} nohup python3 /work/replay_driver.py "
            f"/work/annotated.jsonl --workspace /testbed --run-dir {GRUN} "
            f"--think-cap {self.cfg['think_cap']} "
            f"> {GRUN}/driver.log 2>&1 < /dev/null ) > /dev/null 2>&1 < /dev/null "
            f"& echo driver-started")
        if "driver-started" not in out:
            raise RuntimeError(f"driver launch failed rc={rc}: {out[:300]}")

    def verb_events(self, stop):
        """Poll the guest mailbox for atverb-*.json (file transport; the
        host cannot see the guest fs, so the mailbox rides aenv exec).
        Parsed files are deleted; unparseable (partially written) ones are
        left for the next poll."""
        poll = (f"for f in {GRUN}/atverb-*.json; do [ -e \"$f\" ] || continue; "
                "echo \"@@ $f\"; cat \"$f\"; echo; done")
        poll_errors = 0
        while not stop.is_set():
            sid = self.sid
            if not sid:
                time.sleep(0.4)  # mid-rollback: sandbox being replaced
                continue
            try:
                rc, out = self._exec(poll, sid=sid, timeout=60)
            except Exception as error:  # noqa: BLE001 — bounded transport retry
                rc, out = 255, str(error)
            if rc != 0:
                poll_errors += 1
                if poll_errors >= 5:
                    raise RuntimeError(f"AgentENV mailbox polling failed: {out[:500]}")
                time.sleep(0.4)
                continue
            poll_errors = 0
            if out:
                parsed = []
                for m in re.finditer(r"@@ (\S+)\n(.*?)(?=\n@@ |\Z)", out, re.S):
                    try:
                        parsed.append((m.group(1), json.loads(m.group(2))))
                    except json.JSONDecodeError:
                        continue
                if parsed:
                    self._exec("rm -f " + " ".join(f for f, _ in parsed),
                               sid=sid, timeout=60)
                for _, payload in parsed:
                    yield payload
            time.sleep(0.4)

    def respond(self, req, ok, extra=None):
        if req["verb"] == "rollback":
            if not ok and self.sid:
                self._post_go(req["seq"], {"ok": False})
            return  # at_verb posts the go after the restore, with resume_step
        payload = {"ok": ok}
        if extra:
            payload.update(extra)
        self._post_go(req["seq"], payload)

    def at_verb(self, verb, extra):
        try:
            if verb == "checkpoint":
                return self._checkpoint(extra["label"], extra["seq"])
            if verb == "rollback":
                return self._rollback(extra["label"], extra)
            if verb == "fork":
                return self._fork(extra)
        except Exception as error:
            self.driver_error = f"{verb} failed: {type(error).__name__}: {error}"
            raise
        return {"verb": verb, "latency_us": 0, "status": "failed",
                "note": f"unknown verb {verb}"}

    def _archive_run_logs(self):
        """Best-effort pull of the in-guest driver logs. Called on success
        AND on the wait_done failure paths — a timed-out cell must not
        lose the evidence of where the driver stalled (2026-08-24: the
        first requests validation cell burned its 3600s budget and the
        old code archived nothing)."""
        (self.run_dir / "run").mkdir(exist_ok=True)
        for name in ("steps-log.csv", "driver.log", "exec.log"):
            try:
                (self.run_dir / "run" / name).write_bytes(
                    self._get(f"{GRUN}/{name}"))
            except Exception:  # noqa: BLE001 — file may not exist yet
                pass

    def wait_done(self):
        """Driver gone is only fatal if it stays gone — a rollback replaces
        the whole sandbox (exec fails) for the restore window."""
        t0 = time.time()
        gone_since = None
        while True:
            if self.driver_error:
                self._archive_run_logs()
                raise RuntimeError(self.driver_error)
            if time.time() - t0 > wait_done_timeout_s(3600):
                self._archive_run_logs()
                raise TimeoutError("driver never finished")
            sid = self.sid
            if not sid:
                time.sleep(0.4)  # mid-rollback: sandbox being replaced
                continue
            try:
                rc, out = self._exec(
                    f"test -f {GRUN}/steps-log.csv && echo done || "
                    # [r] anchor: a bare pattern matches this wrapper's own
                    # cmdline and "gone" would never print
                    f"{{ pgrep -f '[r]eplay_driver.py' >/dev/null 2>&1 || "
                    # minimal task images ship no procps (14/21 of the
                    # terminal-bench set died at the 120s "gone" grace,
                    # 2026-09-09): /proc cmdline grep fallback, same anchor
                    f"grep -qs '[r]eplay_driver[.]py' /proc/[0-9]*/cmdline || "
                    f"echo gone; }}",
                    sid=sid, timeout=60)
            except subprocess.TimeoutExpired:
                time.sleep(2)
                continue
            if "done" in out:
                self._archive_run_logs()
                return
            if "gone" in out:
                if gone_since is None:
                    gone_since = time.time()
                elif time.time() - gone_since > 120:
                    self._archive_run_logs()
                    raise RuntimeError("driver died mid-run (see archived logs)")
            else:
                gone_since = None
            time.sleep(2)

    def teardown(self):
        from adapters_git import collect_coverage_probes
        collect_coverage_probes(self.run_dir)
        errors = []
        for sid in {self.sid, *(c["sid"] for c in self.children)}:
            if sid:
                try:
                    api("DELETE", f"/sandboxes/{sid}", timeout=60)
                except Exception as error:  # noqa: BLE001
                    if "-> 404:" not in str(error):
                        errors.append(f"sandbox {sid}: {error}")
        # snapshots persist beyond the sandbox (they are templates) —
        # cumulative mode keeps them too: the server-global store is the
        # metric's subject (no inter-cell store cleanup; the sandboxes
        # above still die — lifecycle)
        if not cumulative_enabled():
            kind = os.environ.get("AGENTVFS_AENV_SNAPSHOT_KIND", "templates")
            for snap in self.snapshots:
                try:
                    api("DELETE", f"/{kind}/{snap}", timeout=300)
                except Exception as error:  # noqa: BLE001
                    if "-> 404:" not in str(error):
                        errors.append(f"snapshot {snap}: {error}")
            if not os.environ.get("AGENTVFS_AENV_NO_GLOBAL_PURGE"):
                # Legacy dedicated-server cleanup only. Isolated experiment
                # servers set AGENTVFS_AENV_NO_GLOBAL_PURGE to preserve every
                # object they did not create.
                import shutil
                for store in SNAP_STORES:
                    if store.exists():
                        for child in store.iterdir():
                            try:
                                shutil.rmtree(child) if child.is_dir() \
                                    else child.unlink()
                            except OSError:
                                pass
        if errors and os.environ.get("AGENTVFS_AENV_STRICT_CLEANUP"):
            raise RuntimeError("AgentENV cleanup failed: " + "; ".join(errors))

    # --------------------------------------------- cumulative store (metric)
    def cumulative_store_paths(self):
        # SNAP_STORES are server-global — nothing to relocate; both summed
        return list(SNAP_STORES) if cumulative_enabled() else []

    def cumulative_store_split(self):
        """fs = the overlaybd layer repository + per-snapshot runtime
        rootfs dirs; mem = the runtime memory dirs."""
        if not cumulative_enabled():
            return None, None, None
        fs = du_bytes(SNAP_STORES[0])
        mem = 0
        rt = SNAP_STORES[1] / "runtime"
        for d in rt.glob("*") if rt.exists() else []:
            fs += du_bytes(d / "rootfs")
            mem += du_bytes(d / "memory")
        return fs, mem, "fs=overlaybd layer repo + runtime rootfs; mem=runtime memory"

    # ---------------------------------------------------------- verbs
    def _checkpoint(self, label, seq):
        store_before = snap_store_bytes()
        t0 = time.perf_counter()
        info = api("POST", f"/sandboxes/{self.sid}/snapshots", {
            "name": re.sub(r"[^A-Za-z0-9_-]+", "_",
                           f"agentstate-{self.iid}-{label}-{os.getpid()}"),
        })
        t_snap = (time.perf_counter() - t0) * 1e6
        snap = info["snapshotID"]
        self.ckpt_snap[label] = snap
        self.ckpt_seq[label] = seq
        self.last_ckpt = label
        self.snapshots.append(snap)
        store_after = snap_store_bytes()
        if os.environ.get("AGENTVFS_AENV_STRICT_STORAGE") and not any(
                root.is_dir() for root in SNAP_STORES):
            raise RuntimeError(f"AgentENV snapshot stores are missing: {SNAP_STORES}")
        m = {
            "verb": "checkpoint", "label": label,
            "latency_us": int(t_snap),
            "status": "ok", "snapshot": snap,
            # API diskSizeMB is the 64 GiB virtual disk, not the delta —
            # host-side apparent-size walk of the snapshot store instead
            "store_bytes_delta": store_after - store_before,
            "rss_bytes_delta": 0,
        }
        self.detail.append(m)
        return m

    def _rollback(self, label, extra):
        snap = self.ckpt_snap[label]
        seq_k = self.ckpt_seq[label]
        # archive the dying lineage's driver log (holds its probe lines)
        try:
            archived = self._get(f"{GRUN}/driver.log")
            (self.run_dir / "run").mkdir(exist_ok=True)
            (self.run_dir / "run" / f"driver-archived-{label}-{extra['seq']}.log"
             ).write_bytes(archived)
        except Exception:  # noqa: BLE001 — forensic only
            pass
        t0 = time.perf_counter()
        api("DELETE", f"/sandboxes/{self.sid}")
        self.sid = None
        t_del = (time.perf_counter() - t0) * 1e6
        t1 = time.perf_counter()
        sb = api("POST", "/sandboxes",
                 {"templateID": snap, "timeout": TTL, "autoPause": False,
                  "allowInternetAccess": False})
        self.sid = sb["sandboxID"]
        self.envd_token = sb.get("envdAccessToken")
        t_create = (time.perf_counter() - t1) * 1e6
        t2 = time.perf_counter()
        self._wait_envd(self.sid)
        t_boot = (time.perf_counter() - t2) * 1e6
        # the resumed sandbox's egress blackholes instead of cold-boot's
        # REJECT — restore fast-fail before the replay re-runs recorded curls
        egress_note = None
        try:
            self._restore_egress_fastfail(self.sid)
        except Exception as e:  # noqa: BLE001 — loud via the verb row
            egress_note = f"egress fastfail: {str(e)[:200]}"
        # the restored fs is at the checkpoint instant: its atverb-<seq_k>
        # (deleted host-side after the snapshot) is resurrected — flush it
        # before the watcher polls again, then answer the parked driver
        self._exec(f"rm -f {GRUN}/atverb-*.json")
        self._restore_n = getattr(self, "_restore_n", 0) + 1
        self._post_go(seq_k, {"ok": True, "resume_step": extra.get("resume_step"),
                              "lineage": f"restore{self._restore_n}"})
        m = {
            "verb": "rollback", "label": label,
            "latency_us": int((time.perf_counter() - t0) * 1e6),
            "delete_us": int(t_del), "create_us": int(t_create),
            "boot_us": int(t_boot),
            "status": "ok" if egress_note is None else "failed",
            "store_bytes_delta": 0, "rss_bytes_delta": 0,
        }
        if egress_note:
            m["note"] = egress_note
        self.detail.append(m)
        return m

    # ---------------------------------------------------------- fork
    def _fork(self, extra):
        """Fork semantics match agentvfs-fc: the verb blocks until all N
        children are envd-ready AND have replayed the suffix to completion.
        The fork-instant probe is checked before suffix execution; suffix
        writes need not preserve that hash. The parent's go goes out only
        then. store_bytes_delta = the children's own writable layers
        (per-runtime overlaybd/upper.data+index under firecracker-work,
        walked host-side at completion; the API exposes no per-sandbox
        store stats). fork_snapshot_bytes records the fork's in-place
        snapshot (a fork-side store cost agentvfs-fc pays at checkpoint
        time instead)."""
        n, label = extra["n"], extra["label"]
        suffix = self.run_dir / f"fork-{label}-suffix.jsonl"
        fork_len = (len(suffix.read_text().splitlines()) if suffix.exists()
                    else 12)
        # inheritance reference: probe file hash at the fork instant
        _, psha = self._exec(f"sha256sum {self.PROBE}"
                             " 2>/dev/null | cut -d' ' -f1")
        pre_snap = self._snap_bytes()
        api_timeout = int(os.environ.get("AGENTVFS_AENV_FORK_API_TIMEOUT_S", "900"))
        t0 = time.perf_counter()
        res = api("POST", f"/sandboxes/{self.sid}/fork",
                  {"count": n, "timeout": TTL}, timeout=api_timeout)
        t_api = (time.perf_counter() - t0) * 1e6
        children = []
        for i, entry in enumerate(res, 1):
            if "sandbox" not in entry:
                children.append({"idx": i, "sid": None, "done": False,
                                 "error": json.dumps(entry.get("error"))[:200]})
                continue
            cid = entry["sandbox"]["sandboxID"]
            self.child_envd_tokens[cid] = entry["sandbox"].get("envdAccessToken")
            child = {"idx": i, "sid": cid}
            self.children.append(child)
            children.append(child)
            bt0 = time.perf_counter()
            try:
                self._wait_envd(cid)
                # children resume from a snapshot too — same broken egress
                self._restore_egress_fastfail(cid)
            except Exception as error:  # noqa: BLE001 — failed children are still owned
                child["error"] = f"{type(error).__name__}: {str(error)[:200]}"
            child["boot_us"] = int((time.perf_counter() - bt0) * 1e6)
        for c in children:
            if c["sid"] and not c.get("error"):
                rc, inherited = self._exec(
                    f"sha256sum {self.PROBE} 2>/dev/null | cut -d' ' -f1",
                    sid=c["sid"])
                c["inherit_probe_sha"] = inherited.strip()
                c["probe_sha_match"] = (rc == 0 and bool(inherited.strip())
                                        and inherited.strip() == psha.strip())
                if not c["probe_sha_match"]:
                    c["error"] = (f"fork inheritance probe mismatch: rc={rc} "
                                  f"expected={psha.strip()} actual={inherited.strip()}")
                    continue
                self._post_go(extra["seq"],
                              {"ok": True, "resume_step": extra["pc"] + 1,
                               "fork_len": fork_len}, sid=c["sid"])
        # wait for every child's steps-log (suffix replayed to completion)
        deadline = time.time() + wait_done_timeout_s(600)
        for c in children:
            if not c["sid"] or c.get("error"):
                c["done"] = False
                continue
            while time.time() < deadline:
                try:
                    rc, out = self._exec(
                        f"test -f {GRUN}/steps-log.csv && echo yes",
                        sid=c["sid"], timeout=60)
                except subprocess.TimeoutExpired:
                    rc, out = 1, ""
                if "yes" in out:
                    break
                time.sleep(2)
            c["done"] = "yes" in out
            c["done_us"] = int((time.perf_counter() - t0) * 1e6)
            try:
                (self.run_dir / "run"
                 / f"child-{label}-{c['idx']}-log.csv").write_bytes(
                    self._get(f"{GRUN}/steps-log.csv", sid=c["sid"]))
            except Exception:  # noqa: BLE001 — forensic only
                pass
            rc, csha = self._exec(f"sha256sum {self.PROBE}"
                                  " 2>/dev/null | cut -d' ' -f1", sid=c["sid"])
            c["post_suffix_probe_rc"] = rc
            c["post_suffix_probe_sha"] = csha.strip()
        # children own one runtime dir each (TempDir agentenv-fc-*);
        # resolve sid -> dir via the child's serial log (the FC socket
        # path) — the dirs are warm-pooled, so time-based attribution
        # races (measured: a child got a dir born 45 min before its fork)
        for c in children:
            if c["sid"] and not c.get("error"):
                storage = self._child_upper_storage(c["sid"])
                c["store_bytes"] = storage["apparent_bytes"]
                c["allocated_store_bytes"] = storage["allocated_bytes"]
        m = {
            "verb": "fork", "label": label, "n": n,
            "resume_step": extra["pc"] + 1, "fork_len": fork_len,
            "latency_us": int((time.perf_counter() - t0) * 1e6),
            "api_us": int(t_api), "api_timeout_s": api_timeout,
            "status": "ok" if (len(children) == n
                               and all(c["sid"] for c in children)
                               and all(c.get("done") for c in children)
                               and all(c.get("probe_sha_match")
                                       for c in children)
                               and not any(c.get("error")
                                           for c in children)) else "failed",
            "children": children, "fork_probe_sha": psha.strip(),
            "store_bytes_delta": sum(c.get("store_bytes", 0) for c in children),
            "allocated_store_bytes_delta": sum(c.get("allocated_store_bytes", 0) for c in children),
            "fork_snapshot_bytes": self._snap_bytes() - pre_snap,
            "rss_bytes_delta": 0,
        }
        self.detail.append(m)
        return m

    # ---------------------------------------------------------- store walk
    def _child_upper_storage(self, sid):
        """Writable-upper storage of a child sandbox. sid -> runtime dir via
        the serial log's FC socket path (pooled dirs make mtime/set-diff
        attribution unreliable)."""
        log = Path(os.environ.get("AGENTVFS_AENV_SERIAL_DIR",
                                  str(AENV_HOME / "logs/serial"))) / sid / "firecracker-stdout.log"
        try:
            head = log.read_text(errors="replace")[:8192]
        except OSError:
            if os.environ.get("AGENTVFS_AENV_STRICT_STORAGE"):
                raise
            return 0
        m = re.search(r"firecracker-work/(agentenv-fc-[^/\"]+)/firecracker\.socket",
                      head)
        if not m:
            if os.environ.get("AGENTVFS_AENV_STRICT_STORAGE"):
                raise RuntimeError(f"cannot resolve runtime upper for sandbox {sid}")
            return 0
        return self._upper_storage(m.group(1))

    @staticmethod
    def _upper_storage(dirname):
        """Apparent and allocated bytes of a runtime's writable upper."""
        apparent = 0
        allocated = 0
        for f in ("upper.data", "upper.index"):
            p = AENV_HOME / "firecracker-work" / dirname / "overlaybd" / f
            try:
                stat = p.stat()
                apparent += stat.st_size
                allocated += stat.st_blocks * 512
            except OSError:
                if os.environ.get("AGENTVFS_AENV_STRICT_STORAGE"):
                    raise
        return {"apparent_bytes": apparent, "allocated_bytes": allocated}

    def _snap_bytes(self):
        base = AENV_HOME / "firecracker-work/managed-snapshots"
        if not self.sid or not base.exists():
            return 0
        total = 0
        for p in base.rglob("*"):
            try:
                if p.is_file():
                    total += p.stat().st_size
            except OSError:
                pass
        return total

    def post_verb(self, req, m):
        """Children already completed inside _fork (agentvfs-fc
        semantics); post_verb only deletes them (always, even on
        failure)."""
        if req["verb"] != "fork":
            return
        # a failed fork's metric row has no children list — deleting
        # nothing must not kill the watcher thread (018 fanout, 2026-09-05:
        # KeyError here stranded the driver's next go-wait)
        for c in m.get("children", []):
            if c["sid"]:
                try:
                    api("DELETE", f"/sandboxes/{c['sid']}", timeout=60)
                except Exception:  # noqa: BLE001
                    pass
