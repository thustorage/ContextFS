#!/usr/bin/env python3
"""agent-state replay driver — executes an annotated trajectory in-sandbox.

Runs inside the instance env (container or guest) and replays the frozen
steps deterministically:

  think  — sleep(seconds, capped by --think-cap; 0 keeps wall time low)
  exec   — bash -c command, cwd = workspace, PATH prepends the conda
           testbed env; offline: PIP_NO_INDEX/PIP_FIND_LINKS point pip at
           the mounted mirror
  write  — write file (pi write-tool semantics)
  edit   — unique oldText->newText replacement (pi edit-tool semantics)
  capture — save an edit's pre-image under run-dir for optional AVC3 operation
           construction (Gate40+ only; ordinary annotated trajectories omit it)
  toolcall — replay one recorded SaaS tool call against the in-guest
           AutomationBench episode world (heap-state family; JSONL to the
           ab_playback serve process — see step_toolcall)
  verb   — checkpoint/fork/rollback: post run/atverb-<seq>.json and wait
           for run/go-<seq>.json from the harness (quiescent point: no
           step in flight). rollback carries resume_step: the driver
           rewinds its pc and replays from there.
  probe  — atomicity-write: create file with deterministic bytes and hold
           the fd open; atomicity-verify: after a restore, read through
           the held fd and a fresh open, compare (A1 shape, Gate 6 style).
           coverage-write/verify: deterministic bytes at one file per
           covered path (/tmp, the conda env, /root); verify checks
           presence+bytes (survival) or absence (the post-checkpoint
           direction — catches state that escapes a scoped restore).
           ticker-start/verify: a DETACHED background ticker (setsid +
           wrapper exit → reparented to init, outside the driver's
           process tree — what an agent's `cmd &` produces; a direct
           child would be captured by criu's tree dump and restored,
           which is NOT what the runtime probe measures). verify checks
           the process (pgrep) and the logfile (present/sequential/
           growing) against the expectation. All probes print structured
           COVERAGE-PROBE lines to stderr; pass/fail interpretation is
           the adapter's, per arm.

Per-step log to run/steps-log.csv:
idx,orig,lineage,kind,detail,started,dur_s,rc (orig = frozen-trajectory
index; lineage = main / restoreN / child-<fork>-<i>). exec steps capture
combined stdout/stderr (tail-capped) into run/exec.log, one entry per
step with idx/orig/lineage — so a mismatched rc is debuggable. A STEP
json line per step also goes to stderr (the only channel that survives
restores on every arm).
"""
import argparse
import base64
import csv
import fcntl
import hashlib
import json
import os
import re
import select
import shutil
import signal
import subprocess
import sys
import time
import urllib.request
from pathlib import Path


def proc_has(needle: str) -> bool:
    """Is a process whose cmdline matches `needle` alive? pgrep -f with a
    /proc fallback: minimal task images (no procps) still carry /proc
    (terminal-bench slim images crashed probe_ticker_verify on the missing
    pgrep binary — the tb-agentvfs-fc reset cells, 2026-09-08). pgrep gets
    the needle unchanged (its bracket form guards against matching the
    spawning shell's argv); the /proc scan strips brackets (plain substring;
    this driver's own cmdline never contains it)."""
    try:
        return subprocess.run(["pgrep", "-f", needle],
                              capture_output=True).returncode == 0
    except FileNotFoundError:
        pass
    hay = needle.replace("[", "").replace("]", "").encode()
    for name in os.listdir("/proc"):
        if not name.isdigit():
            continue
        try:
            if hay in Path(f"/proc/{name}/cmdline").read_bytes():
                return True
        except OSError:
            continue
    return False

def apply_unified_diff(text, diff):
    """Apply a unified diff to text. Exact hunk placement at the stated line
    numbers, with a small search window for drift (GUI-origin diffs apply to
    quasi-deterministic state). Raises ValueError when a hunk cannot apply."""
    lines = text.splitlines(keepends=True)
    # difflib-generated lines lack trailing newlines when the source file
    # had none; keepends keep the patch faithful
    hunks = []
    cur = None
    for raw in diff.splitlines():
        if raw.startswith("@@"):
            m = re.match(r"@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@", raw)
            if not m:
                raise ValueError(f"bad hunk header: {raw}")
            cur = {"old_start": int(m.group(1)), "lines": []}
            hunks.append(cur)
        elif cur is not None and raw[:1] in (" ", "-", "+"):
            cur["lines"].append(raw)
    out = []
    src = 0  # 0-based cursor into lines
    for h in hunks:
        want = [l[1:] for l in h["lines"] if l[0] in (" ", "-")]
        at = h["old_start"] - 1
        found = None
        for cand in range(max(0, at - 20), min(len(lines), at + 21)):
            if [l.rstrip("\n") for l in lines[cand:cand + len(want)]] == want:
                found = cand
                break
        if found is None:
            raise ValueError(f"hunk at -{h['old_start']} does not apply")
        out.extend(lines[src:found])
        for l in h["lines"]:
            if l[0] == " ":
                out.append(lines[found]); found += 1
            elif l[0] == "-":
                found += 1
            else:
                out.append(l[1:] if l[1:].endswith("\n") else l[1:] + "\n")
        src = found
    out.extend(lines[src:])
    return "".join(out)


class Driver:
    def __init__(self, steps, workspace, run_dir, think_cap, exec_env,
                 transport="file", gui_mode="auto", gui_verify_dir=None,
                 gui_timeout=60):
        self.steps = steps
        self.pc = 0
        self.workspace = workspace
        self.run_dir = Path(run_dir)
        self.think_cap = think_cap
        self.exec_env = exec_env
        self.transport = transport
        # osworld-gen trajectory kinds (marker/gui/read) — Phase OSW:
        # gui_mode: exec (run pyautogui code in-guest), skip (log only),
        # auto (exec iff a display + pyautogui are reachable)
        self.gui_mode = gui_mode
        self.gui_verify_dir = Path(gui_verify_dir) if gui_verify_dir else None
        self.gui_timeout = gui_timeout
        self.phase = None
        self._gui_usable = None
        # automationbench-gen toolcall steps (heap-state family): the
        # long-lived ab_playback serve process holding the episode world.
        # None until the first toolcall step; a broken helper resets it to
        # None so the failure repeats loudly per step instead of wedging.
        self._ab_proc = None
        # Phase 16 census step markers (armed via guest-init.sh's
        # AGENTVFS_CENSUS=1; no-op otherwise — non-census arms unchanged)
        self.census_markers = os.environ.get("AGENTVFS_CENSUS") == "1"
        # Phase 25/26 block-hybrid sync-point checkpoints: armed by the
        # kernel cmdline flag (the block adapter adds it to boot_args; no
        # guest-init change needed — see wait_go).
        try:
            cmdline = Path("/proc/cmdline").read_text()
        except OSError:
            cmdline = ""
        self._cmdline = cmdline
        self.block_sync = "asblocksync=1" in cmdline
        # p122 fs-arm drained in-place rollback: the adapter writes
        # asfsdrain=1 when the fs arm's rollback mode is drained in-place
        # (the post-flip default; AGENTVFS_FC_RBDRAIN=0 withholds the leg —
        # the witness-only pre-p122 posture, the spike's negative control).
        # The drain is quiesce+sync only — no freeze (there is no upper sb
        # to jbd2-checkpoint; the virtiofs root's dirty mass is MAP_SHARED
        # pages, which the sync flushes as ordinary writes).
        self.fs_drain = "asfsdrain=1" in cmdline
        # Phase 34 freeze-point verbs (block arm): the checkpoint/tail
        # harvest reads the paused upper's ext4 HOME BLOCKS host-side
        # (debugfs — no journal replay). A guest sync COMMITS journal
        # transactions but does not CHECKPOINT them (jbd2 checkpoints on
        # unmount / freeze / journal-space pressure only — fs/jbd2/
        # journal.c), and blocks re-dirtied by the dig's constant appenders
        # (the ticker, exec.log) are pinned away from home writeback — so
        # the harvested image can be seconds-stale in patches (live files
        # stat as unallocated "dead slots"; whole recent subtrees absent;
        # stale content). ext4_freeze (FIFREEZE → jbd2_journal_flush) is
        # the LVM-snapshot contract for exactly this reader: sync + flush
        # + full checkpoint → home blocks == the fs state. The upper mount
        # rides into the guest root at _UPPER_MOUNT (block-overlay initrd).
        self._upper_frozen_fd = None
        # Phase 30: the in-place rollback's manifest accumulator (RBCHUNK
        # lines ahead of the GO; a bare "rb" token applies them).
        self._rb_chunks = []
        # Phase 37: the last rollback's MODE, re-pinned from every rollback
        # GO's lineage token (lin:inplaceN vs lin:restoreN) — a VM restore
        # rewinds this driver's memory, so the mode can only ever ride the
        # GO that follows the rollback. Ticker probes resolve their
        # expect_inplace against it.
        self._rb_inplace = False
        # Phase 43: the guest-side DRAIN (block arm, in-place rollback) —
        # quiesce userspace (SIGSTOP sweep) BEFORE the freeze, apply with
        # inode replacement (rbapply --drain), then CONT. _drain_armed
        # marks the live drain window; _drain_stopped is the CONT set;
        # _drain_stop_ms rides the helper's RBDRAIN report.
        self._drain_armed = False
        self._drain_stopped = []
        self._drain_stop_ms = 0
        self._drain_watchdog = None
        self.log_rows = []
        self.verb_seq = 0
        self.probe_fds = {}
        self.probe_expect = {}
        # lineage label for rc pairing: "main" until a rollback go-payload
        # renames it (restore1, restore2, ...); fork children set their own
        self.lineage = "main"
        # conda env root (for the coverage marker inside the env)
        conda_bin = os.environ.get("AGENTSTATE_CONDA_ENV") \
            or "/opt/miniconda3/envs/testbed/bin"
        self.conda_root = str(Path(conda_bin).parent) \
            if conda_bin.endswith("/bin") else conda_bin

    def log(self, idx, kind, detail, started, dur, rc):
        orig = self.steps[idx].get("orig") if 0 <= idx < len(self.steps) else None
        self.log_rows.append(
            [idx, orig, self.lineage, kind,
             detail.replace("\n", "\\n")[:200],
             f"{started:.3f}", f"{dur:.3f}", rc]
        )
        # one durable per-step record on stderr (driver.log / serial
        # console): survives restores via the adapters' log archives, so
        # the comparator sees every lineage, not just the final one
        print(f"STEP {json.dumps({'idx': idx, 'orig': orig, 'lin': self.lineage, 'kind': kind, 'rc': rc})}",
              file=sys.stderr, flush=True)

    def _exec_log(self, idx, command, rc, out):
        """Append one exec step's captured output to run/exec.log.
        Open/append/close per entry: a persistent fd would be seen by criu
        (restore validates backing-file sizes against dump time)."""
        entry = (f"=== exec idx={idx} orig={self.steps[idx].get('orig')} "
                 f"lineage={self.lineage} rc={rc} cmd={command[:160]}\n")
        try:
            with open(self.run_dir / "exec.log", "ab") as fh:
                fh.write(entry.encode())
                fh.write(out[-262144:])  # tail-capped; errors live at the end
                if not out.endswith(b"\n"):
                    fh.write(b"\n")
        except OSError as e:
            print(f"exec.log write failed: {e}", file=sys.stderr)

    def _census_marker(self, payload):
        # Phase 16: in-band step boundary for the daemon's census stream
        # (the virtio-fs root is the agentvfs mount; the daemon intercepts
        # this xattr when armed). Best-effort: never fail a step on it.
        if not self.census_markers:
            return
        try:
            os.setxattr("/", "user.agentvfs.census", payload.encode())
        except OSError:
            pass

    # Phase 34 freeze-point helpers (the wait_go comment above has the why).
    _FIFREEZE = 0xC0045877
    _FITHAW = 0xC0045878
    _UPPER_MOUNT = "/mnt/rwupper"

    def _freeze_upper(self):
        fd = os.open(self._UPPER_MOUNT, os.O_RDONLY | os.O_DIRECTORY)
        try:
            fcntl.ioctl(fd, self._FIFREEZE)
        except OSError:
            os.close(fd)
            raise
        return fd

    def _thaw_upper(self):
        fd, self._upper_frozen_fd = self._upper_frozen_fd, None
        if fd is None:
            return
        try:
            fcntl.ioctl(fd, self._FITHAW)
        finally:
            os.close(fd)

    # ------------------------------------------------------ Phase 43 drain
    # The guest-side drain (spec docs/superpowers/specs/2026-08-19-agentvfs-
    # phase42-block-drain-design.md): the block arm's answer to the Phase 39
    # recorded residual (kept-open-fd / MAP_SHARED resurrection). Key
    # ordering: quiesce processes BEFORE freezing the fs, never the reverse
    # — a task reaches state T only after its in-flight syscalls complete,
    # so at FIFREEZE there are zero in-flight writes and zero blocked
    # writers, and FITHAW releases nothing. The freeze's role narrows to
    # the jbd2 checkpoint the host harvest needs (Phase 34), plus a
    # tripwire. Scope: the drain rides the rollback ATVERB only;
    # checkpoint/fork stay freeze-only (they discard nothing and must not
    # pay a stop). On the restore path (AGENTVFS_FC_ROLLBACK=restore) the
    # drain arms harmlessly — the stopped tasks die with the VM.
    _DRAIN_CANCEL = "/dev/shm/drain-cancel"  # tmpfs — writable under the freeze

    # The dead-man watchdog: 30 s of GUEST-LIVE time (an FC pause stops the
    # guest clock) without the cancel file → best-effort FITHAW + CONT-all.
    # A misfire is harmless (CONT on a running task is a no-op; FITHAW on
    # an unfrozen sb errors and is ignored). Sleeps in-process — no shell
    # children for the sweep to chase.
    _DRAIN_WATCHDOG_SRC = (
        "import os, sys, time, fcntl, signal\n"
        "cancel = '/dev/shm/drain-cancel'\n"
        "t0 = time.monotonic()\n"
        "while time.monotonic() - t0 < 30.0:\n"
        "    if os.path.exists(cancel):\n"
        "        sys.exit(0)\n"
        "    time.sleep(0.1)\n"
        "try:\n"
        "    fd = os.open('/mnt/rwupper', os.O_RDONLY | os.O_DIRECTORY)\n"
        "    try:\n"
        "        fcntl.ioctl(fd, 0xC0045878)\n"
        "    except OSError:\n"
        "        pass\n"
        "    os.close(fd)\n"
        "except OSError:\n"
        "    pass\n"
        "me = os.getpid()\n"
        "for name in os.listdir('/proc'):\n"
        "    if not name.isdigit():\n"
        "        continue\n"
        "    pid = int(name)\n"
        "    if pid in (1, 2, me):\n"
        "        continue\n"
        "    try:\n"
        "        os.kill(pid, signal.SIGCONT)\n"
        "    except OSError:\n"
        "        pass\n"
        "print('RBDRAIN_WATCHDOG fired=1', flush=True)\n")

    def _drain_enabled(self):
        """Default ON on the block arm (wait_go arms only for verb ==
        rollback when block_sync); asrbdrain=0 on the cmdline opts out (the
        AGENTVFS_FC_RBDRAIN=0 A/B continuity arm — mirrors asrbapply=0).
        Requires the compiled helper: the python apply has no drain mode,
        so asrbapply=0 (or an absent helper) disables both."""
        if "asrbdrain=0" in self._cmdline:
            return False
        return self._rb_helper_ok()

    def _drain_arm_watchdog(self):
        try:
            os.unlink(self._DRAIN_CANCEL)
        except OSError:
            pass
        self._drain_watchdog = subprocess.Popen(
            ["setsid", "python3", "-c", self._DRAIN_WATCHDOG_SRC,
             "agentvfs-drain-watchdog"],
            stdin=subprocess.DEVNULL, stdout=sys.stdout, stderr=sys.stderr)

    def _drain_stop_all(self):
        """The two-pass SIGSTOP sweep + the all-T wait; returns the stop
        wall in ms. Exclusions: self (the driver), PID 1, kthreadd (2),
        kernel threads (ppid 2), the watchdog (pid + cmdline marker).
        ≤100 ms polls inside a 30 s budget (the p32/p41 lesson: a 10 s
        over-sleep delays but never wedges or falsely fails); a timeout is
        a loud failure naming the unstoppable pids (the watchdog
        un-wedges)."""
        t0 = time.monotonic()
        excluded = {os.getpid(), 1, 2}
        if self._drain_watchdog is not None:
            excluded.add(self._drain_watchdog.pid)

        def targets():
            out = []
            for name in os.listdir("/proc"):
                if not name.isdigit():
                    continue
                pid = int(name)
                if pid in excluded:
                    continue
                try:
                    with open(f"/proc/{pid}/stat") as fh:
                        stat = fh.read()
                    with open(f"/proc/{pid}/cmdline", "rb") as fh:
                        cmd = fh.read()
                except OSError:
                    continue
                if b"agentvfs-drain-watchdog" in cmd:
                    continue
                rest = stat[stat.rfind(")") + 2:].split()
                state, ppid = rest[0], int(rest[1])
                if ppid == 2:
                    continue
                out.append((pid, state))
            return out

        stopped = []
        for _pass in range(20):
            new = 0
            for pid, state in targets():
                if state in ("R", "S", "D"):
                    try:
                        os.kill(pid, signal.SIGSTOP)
                        stopped.append(pid)
                        new += 1
                    except OSError:
                        pass
            if not new:   # a full pass found no new unstopped pid (fork races absorbed)
                break
        deadline = t0 + 30.0
        while True:
            not_t = []
            for pid in stopped:
                try:
                    with open(f"/proc/{pid}/stat") as fh:
                        stat = fh.read()
                except OSError:
                    continue   # gone mid-window (OOM-kill wakes stopped tasks to die)
                state = stat[stat.rfind(")") + 2:].split()[0]
                if state in ("Z", "X", "x"):
                    # Dead mid-sweep: SIGSTOP loses to an in-flight exit,
                    # and a zombie holds neither execution context nor fs
                    # handles — nothing left to drain. (The p126-era lazy
                    # kernel exposed this: pid swept in R/S/D, then reaped
                    # to Z before reaching T -> the wait never resolved.)
                    continue
                if state not in ("T", "t"):
                    not_t.append(f"{pid}:{state}")
            if not not_t:
                break
            if time.monotonic() > deadline:
                raise RuntimeError(
                    f"drain sweep: pids never reached T: {not_t}")
            time.sleep(0.1)
        self._drain_stopped = stopped
        stop_ms = int((time.monotonic() - t0) * 1000)
        print(f"RBDRAIN_SWEPT n={len(stopped)} stop_ms={stop_ms}", flush=True)
        return stop_ms

    def _drain_arm(self):
        """ATVERB(rollback) on the block arm: the watchdog, then the sweep
        (wait_go's sync+FIFREEZE follows — quiesce processes BEFORE
        freezing the fs, never the reverse)."""
        self._drain_arm_watchdog()
        self._drain_armed = True
        try:
            self._drain_stop_ms = self._drain_stop_all()
        except Exception:
            self._drain_cleanup()
            raise

    def _drain_cleanup(self):
        """CONT the sweep set (ESRCH-tolerant) + cancel the watchdog.
        Idempotent: rides the GO rb path (post-apply) and the
        _wait_go_serial finally — any exit from the wait must leave the
        guest running and unfrozen (the watchdog is the 30 s backstop)."""
        if not self._drain_armed:
            return
        self._drain_armed = False
        for pid in self._drain_stopped:
            try:
                os.kill(pid, signal.SIGCONT)
            except OSError:
                pass
        self._drain_stopped = []
        try:
            Path(self._DRAIN_CANCEL).touch()
        except OSError:
            pass
        wd, self._drain_watchdog = self._drain_watchdog, None
        if wd is not None:
            try:
                wd.wait(timeout=5)
            except Exception:
                pass

    def wait_go(self, verb, extra):
        # Phase 25/26 block-hybrid: the block arm's checkpoint harvest reads
        # the paused VM's upper image host-side. On the guest kernel
        # (6.17.0-35), fsync of an overlayfs in-place OVERWRITE does not
        # reliably push the content to the backing device (the
        # p26-upper-visibility spike: create+fsync lands, overwrite+fsync
        # lags to the next sync/writeback, sync always lands). A checkpoint
        # is a sync-point contract on the block arm: sync the guest before
        # posting so the harvested CAS state is exactly the
        # trajectory-visible state. Marker-gated on the asblocksync=1
        # cmdline flag — fs-arm behavior is byte-identical without it.
        # rollback is a sync-point too (Phase 30): the in-place rollback's
        # pre-checkpoint harvest must see the tail the trajectory wrote —
        # on the restore path the upper is discarded and the sync is a
        # harmless no-op.
        # Phase 34: sync is NOT enough for a host-side reader — it commits
        # journal transactions without checkpointing them (jbd2 checkpoints
        # on unmount/freeze/space-pressure only), and the dig's constant
        # appenders keep re-dirtying the same dir/inode blocks so their
        # home copies stay seconds-stale: the harvest then reads a torn
        # upper (live files as dead slots, recent subtrees absent, stale
        # content). The sync point is upgraded to a FREEZE point:
        # FIFREEZE the upper sb (sync implied by freeze_super) and thaw on
        # the GO.
        self.verb_seq += 1
        seq = self.verb_seq
        if self.block_sync and verb in ("checkpoint", "fork", "rollback"):
            # Phase 43: a rollback ATVERB arms the DRAIN first — quiesce
            # processes BEFORE freezing the fs, never the reverse. Today's
            # freeze-first order had a release window: writers blocked at
            # sb_start_write during the freeze are released by FITHAW and
            # complete between thaw and apply — onto delta files (holed by
            # the kept-open fd) or non-delta files (an uncoverable
            # resurrection). SIGSTOP-first empties the window by
            # construction. checkpoint/fork stay freeze-only — they
            # discard nothing and must not pay a stop.
            if verb == "rollback" and self._drain_enabled():
                self._drain_arm()
            os.sync()
            # Phase 34: then FREEZE the upper sb — the sync commits journal
            # transactions but leaves home blocks stale; the freeze forces
            # the full checkpoint the host-side harvest requires. A failure
            # is loud: a stale harvest is a wrong-state bug, never silent.
            # Thawed on the GO (before any rollback apply). Phase 43: with
            # the drain armed the freeze is instant (no active writers,
            # none blocked) and its role narrows to the jbd2 checkpoint the
            # host harvest needs — plus a tripwire.
            self._upper_frozen_fd = self._freeze_upper()
        elif self.fs_drain and verb == "rollback":
            # p122 (fs arm): the drained in-place rollback — quiesce the
            # workload (the p42 sweep: SIGSTOP + all-T wait + watchdog),
            # then sync so every guest-dirty page lands in the OLD tree
            # pre-swap, then ack. The host swaps only after the ack; the
            # GO releases (the finally below CONTs). No freeze: there is
            # no upper sb, and the virtiofs root has no journal to
            # checkpoint. checkpoint/fork stay drain-free — they discard
            # nothing and must not pay a stop (the p43 rule).
            #
            # The ack carries the SEQ: the drain arms inside wait_go, so
            # it prints BEFORE this verb's ATVERB (which _wait_go_serial
            # emits below) — a count-based host wait races (the ack is
            # already in guest.log when the host sees the ATVERB), the
            # seq tag never does. If the sweep raises, the driver dies
            # before the ATVERB: the host's go-wait times out loudly and
            # the guest.log names the unstoppable pids.
            self._drain_arm()
            _sync_t0 = time.monotonic()
            os.sync()
            print(
                f"RBDRAIN_SYNCED seq={seq} n={len(self._drain_stopped)} "
                f"stop_ms={self._drain_stop_ms} "
                f"sync_ms={int((time.monotonic() - _sync_t0) * 1000)}",
                flush=True,
            )
        if self.transport == "serial":
            return self._wait_go_serial(verb, extra, seq)
        return self._wait_go_file(verb, extra, seq)

    def _wait_go_file(self, verb, extra, seq):
        at = self.run_dir / f"atverb-{seq}.json"
        temporary = at.with_name(f".{at.name}.tmp")
        temporary.write_text(json.dumps({"seq": seq, "verb": verb, **extra,
                                        "pc": self.pc, "ts": time.time()}))
        os.replace(temporary, at)
        go = self.run_dir / f"go-{seq}.json"
        # The budget counts POLLS, not wall time: a restore can re-anchor
        # the guest clock (AgentENV delete+create-from-snapshot starts the
        # resumed VM at host now) or suspend the process across the whole
        # inter-verb segment — a wall deadline anchored at park time is
        # already expired when the restored driver resumes (the 003
        # agentenv reset death: exec-heavy segment > 900 s). 18000 x 50 ms
        # = the same 900 s of actual waiting.
        for _ in range(18000):
            if go.exists():
                try:
                    return json.loads(go.read_text())
                except (json.JSONDecodeError, FileNotFoundError):
                    pass
            time.sleep(0.05)
        raise TimeoutError(f"go seq={seq} ({verb}) timed out")

    def _wait_go_serial(self, verb, extra, seq):
        """Guest-side protocol: ATVERB out on the serial console, GO lines
        back from the host FIFO ("GO <seq> [resume_step|-]"). The rollback
        manifest rides RBCHUNK lines AHEAD of the GO (the tty canonical
        line limit ~4095 B makes a single-line token unsafe at dig-sized
        deltas); a bare "rb" token on the GO line triggers the apply."""
        payload = {"seq": seq, "verb": verb, **extra, "pc": self.pc}
        print(f"ATVERB {seq} {verb} {json.dumps(payload)}", flush=True)
        buf = ""
        try:
            return self._wait_go_serial_loop(verb, seq, buf)
        finally:
            # Any exit from the wait (GO, timeout, apply failure) must
            # leave the upper writable — a forgotten freeze wedges the
            # guest on its next write. Phase 43: and the guests' tasks
            # CONT'd with the watchdog cancelled — a forgotten stop wedges
            # the workload.
            self._thaw_upper()
            self._drain_cleanup()

    def _wait_go_serial_loop(self, verb, seq, buf):
        # Poll-count budget, not wall time (same restore-suspend argument as
        # _wait_go_file): 1800 select ticks x 0.5 s = the same 900 s.
        for _ in range(1800):
            r, _, _ = select.select([sys.stdin], [], [], 0.5)
            if not r:
                continue
            chunk = os.read(sys.stdin.fileno(), 4096)
            if not chunk:
                continue
            buf += chunk.decode(errors="replace")
            while "\n" in buf:
                line, buf = buf.split("\n", 1)
                parts = line.strip().split()
                if len(parts) == 2 and parts[0] == "RBCHUNK":
                    self._rb_chunks.append(parts[1])
                    continue
                if len(parts) >= 2 and parts[0] == "GO" and parts[1] == str(seq):
                    # The freeze's job ended with the host's verb work;
                    # thaw BEFORE any apply (the apply writes the upper).
                    t_go = time.monotonic()
                    self._thaw_upper()
                    t_thawed = time.monotonic()
                    res = {"ok": True}
                    if len(parts) >= 3 and parts[2] != "-":
                        res["resume_step"] = int(parts[2])
                    for tok in parts[3:]:
                        if tok.startswith("fork:"):
                            res["fork_len"] = int(tok.split(":")[1])
                        elif tok.startswith("lin:"):
                            res["lineage"] = tok.split(":", 1)[1]
                            # lin:inplaceN vs lin:restoreN — the rollback's
                            # mode (Phase 37; ticker probes resolve on it)
                            self._rb_inplace = res["lineage"].startswith(
                                "inplace")
                        elif tok == "rb":
                            # Phase 30: the block arm's IN-PLACE rollback —
                            # apply the accumulated RBCHUNK manifest through
                            # the overlay mount BEFORE the resume jump
                            # (kernel-coherent, no VM restore envelope).
                            was_draining = self._drain_armed
                            res["rb_ops"] = self.apply_rb_manifest(
                                "".join(self._rb_chunks))
                            self._rb_chunks = []
                            # the apply window's guest-side split: GO receipt
                            # → thaw → apply done (the host's apply_us window
                            # additionally holds the driver's select wakeup
                            # and the serial/fifo leg)
                            print("RBAPPLY_T go_thaw_ms=%d thaw_apply_ms=%d"
                                  % (int((t_thawed - t_go) * 1000),
                                     int((time.monotonic() - t_thawed) * 1000)),
                                  flush=True)
                            # Phase 43: CONT only AFTER the drained apply —
                            # the replace-apply's orphan guarantee holds
                            # while every recorded holder is stopped.
                            if was_draining:
                                t_cont = time.monotonic()
                                self._drain_cleanup()
                                print("RBDRAIN_SPLIT stop_ms=%d cont_ms=%d"
                                      % (self._drain_stop_ms,
                                         int((time.monotonic() - t_cont) * 1000)),
                                      flush=True)
                    return res
        raise TimeoutError(f"go seq={seq} ({verb}) timed out")

    def apply_rb_manifest(self, b64):
        """Phase 30: replay the rollback's tree_delta ops through the live
        fs. The block arm's side-mounted control plane (/mnt/agentvfs, RO)
        serves the rolled-back tree; every write a plain syscall
        (kernel-coherent — no page-cache games, no host-side ext4 surgery).

        Phase 31+ (rollback pack): when the daemon assembled a rollback
        pack (one synthetic file at /mnt/agentvfs/.agentvfs-rbpack holding
        every changed file's content + restore metadata), the content side
        collapses to ONE streamed read of it; v2 (Phase 34) also carries
        the ordered op list, so the pack IS the manifest and the serial
        RBCHUNK channel is skipped entirely (the adapter sees the verb's
        pack_manifest flag). v1 packs and no-pack deltas still ride the
        RBCHUNK manifest below (per-op control-plane lookups remain as the
        last fallback). Prints RBAPPLIED for the host's timing
        endpoint. Any failure raises: a half-applied rollback is a
        wrong-state bug, never silent.

        Phase 34 (the §4w lever, MEASURED): the compiled helper rbapply
        (baked into the fixture at _RB_HELPER) applies the same manifest in
        C. Verdict on the reset dig (guest-side RBAPPLY_SPLIT, c3's 424-op
        rollback): python 11–17 ms vs C 10–19 ms — identical within noise;
        the §4v "~3 ms/op python" figure was the serial-transport/poll
        window, never the apply. Helper kept (landed + tested); the real
        residual it exposed is the manifest's serial transport (~1.1 s of
        RBCHUNK pacing+echo at 424 ops — the manifest-over-pack lever).
        Absent helper → the python paths below, unchanged (older fixtures,
        fs arm).

        Phase 43: with the drain armed (block-sync rollback, helper
        present, asrbdrain!=0) the helper runs --drain — the holder sweep,
        the replace-apply, the RBDRAIN report. The python paths below stay
        pre-drain (they never run drained: _drain_enabled requires the
        helper)."""
        tsv = base64.b64decode(b64)
        if self._rb_helper_ok():
            return self._rb_apply_helper(
                tsv, drain=self._drain_armed, stop_ms=self._drain_stop_ms)
        pack_ops = pack = None
        try:
            with open("/mnt/agentvfs/.agentvfs-rbpack", "rb") as fh:
                pack_ops, pack = self._rb_pack_parse(fh.read())
        except FileNotFoundError:
            pass
        if pack_ops is not None:
            # v2 (Phase 34): the pack carries the apply order — the serial
            # manifest is not even sent (the adapter skips the RBCHUNK
            # channel when the verb's pack_manifest flag is set).
            lines = [f"RB\t{op}\t/{rel}" for op, rel in pack_ops]
        else:
            lines = [l for l in tsv.decode().splitlines()
                     if l.startswith("RB\t")]
        t_apply0 = time.monotonic()
        if pack is not None:
            n = self._rb_apply_packed(lines, pack)
        else:
            n = self._rb_apply_percp(lines)
        t_applied = time.monotonic()
        os.sync()
        t_synced = time.monotonic()
        # same split line the compiled helper prints (host timing endpoint
        # stays RBAPPLIED; the split is the transport-free apply cost)
        print(f"RBAPPLY_SPLIT apply_ms={int((t_applied - t_apply0) * 1000)}"
              f" sync_ms={int((t_synced - t_applied) * 1000)}", flush=True)
        print(f"RBAPPLIED ops={n} pack={1 if pack is not None else 0}",
              flush=True)
        return n

    _RB_HELPER = "/opt/agentstate/rbapply"

    def _rb_helper_ok(self):
        """The compiled helper when baked AND not A/B'd off (asrbapply=0)."""
        if "asrbapply=0" in self._cmdline:
            return False
        return os.path.exists(self._RB_HELPER)

    def _rb_apply_helper(self, tsv, drain=False, stop_ms=0):
        """Run the compiled helper: manifest on stdin, pack read by the
        helper itself (it prints the RBAPPLIED endpoint line, re-printed
        here verbatim so the host's watch keeps one shape). Phase 43: cwd
        is "/" (not the inherited /testbed — a stopped process cwd'd into
        a delete-op dir sees getcwd ENOENT post-CONT, the recorded Phase
        38 class; the apply must not pin a delta dir through its own cwd),
        and --drain rides argv with the sweep's stop_ms — the helper then
        prints its RBDRAIN line ahead of RBAPPLIED, both relayed here."""
        argv = [self._RB_HELPER]
        if drain:
            argv += ["--drain", str(stop_ms)]
        proc = subprocess.run(argv, input=tsv, capture_output=True, cwd="/")
        out = proc.stdout.decode(errors="replace").strip()
        err = proc.stderr.decode(errors="replace").strip()
        if proc.returncode != 0:
            raise RuntimeError(
                f"rbapply helper rc={proc.returncode}: {err[:2000]}")
        # relay helper diagnostics (the RBAPPLY_SPLIT phase line) to the
        # console so the guest.log keeps them
        if err:
            print(err, flush=True)
        lines = out.splitlines()
        rbdrain = [l for l in lines if l.startswith("RBDRAIN ops=")]
        rbapplied = [l for l in lines if l.startswith("RBAPPLIED ops=")]
        if len(rbapplied) != 1:
            raise RuntimeError(f"rbapply helper bad output: {out!r}")
        parts = rbapplied[0].split()
        if (len(parts) != 3 or not parts[1].startswith("ops=")
                or parts[2] not in ("pack=0", "pack=1")):
            raise RuntimeError(f"rbapply helper bad output: {out!r}")
        if drain and len(rbdrain) != 1:
            raise RuntimeError(
                f"rbapply helper: drain armed but no RBDRAIN line: {out!r}")
        # the RBDRAIN line first (the host's gate-B parse), then the usuals
        for line in rbdrain:
            print(line, flush=True)
        # which apply ran must be unambiguous in the record (the python and
        # C paths print the same RBAPPLIED shape by design)
        print(f"RBAPPLY helper=1", flush=True)
        print(rbapplied[0], flush=True)
        return int(parts[1][4:])

    def _rb_xsync(self, path, csv_text, follow=True):
        """Set exactly the op's xattr set: rewrite/add the given pairs and
        remove user.* leftovers a bare copy would leave behind (the
        lossless-stamp half of the manifest)."""
        keep = set()
        for kv in filter(None, csv_text.split(",")):
            name, hexv = kv.split("=", 1)
            os.setxattr(path, name, bytes.fromhex(hexv), follow_symlinks=follow)
            keep.add(name)
        for name in os.listxattr(path, follow_symlinks=follow):
            if name.startswith("user.") and name not in keep:
                os.removexattr(path, name, follow_symlinks=follow)

    def _rb_xsync_pairs(self, path, pairs, follow=True):
        """_rb_xsync over decoded name->bytes pairs (the pack wire carries
        raw values, not hex)."""
        for name, val in pairs.items():
            os.setxattr(path, name, val, follow_symlinks=follow)
        for name in os.listxattr(path, follow_symlinks=follow):
            if name.startswith("user.") and name not in pairs:
                os.removexattr(path, name, follow_symlinks=follow)

    @staticmethod
    def _rb_pack_parse(buf):
        """Parse the daemon's rollback pack. v2 ("RBPK" + u32 version,
        Phase 34): the ordered op section (u32 count; per op u8 kind,
        u16 path) leads the content entries — the pack IS the manifest
        (the serial RBCHUNK channel is skipped for v2). v1 (no magic):
        entry_count + entries only, and the op list keeps riding the
        RBCHUNK manifest. Strict bounds checks — a malformed or truncated
        pack raises (a half-applied rollback is a wrong-state bug).
        Returns (ops, entries): ops = the apply-order [(kind_str, relpath)]
        for v2 else None; entries = {relpath: (kind, mode, uid, gid,
        mtime_sec, mtime_nsec, xattrs, content)}."""
        off = 0

        def take(n):
            nonlocal off
            if off + n > len(buf):
                raise RuntimeError(
                    f"rb pack: truncated at {off}+{n} of {len(buf)}")
            b = buf[off:off + n]
            off += n
            return b

        KINDS = {0: "file", 1: "symlink", 2: "mkdir", 3: "delete"}
        ops = None
        if buf[:4] == b"RBPK":
            take(4)  # the magic itself
            version = int.from_bytes(take(4), "little")
            if version != 2:
                raise RuntimeError(f"rb pack: unknown version {version}")
            op_count = int.from_bytes(take(4), "little")
            ops = []
            for _ in range(op_count):
                kind = take(1)[0]
                if kind not in KINDS:
                    raise RuntimeError(f"rb pack: bad op kind {kind}")
                path = take(int.from_bytes(take(2), "little")).decode()
                ops.append((KINDS[kind], path))

        count = int.from_bytes(take(4), "little")
        entries = {}
        for _ in range(count):
            kind = take(1)[0]
            path = take(int.from_bytes(take(2), "little")).decode()
            mode = int.from_bytes(take(4), "little")
            uid = int.from_bytes(take(4), "little")
            gid = int.from_bytes(take(4), "little")
            mtime_sec = int.from_bytes(take(8), "little", signed=True)
            mtime_nsec = int.from_bytes(take(4), "little")
            xa = {}
            for _ in range(int.from_bytes(take(2), "little")):
                name = take(int.from_bytes(take(2), "little")).decode()
                xa[name] = take(int.from_bytes(take(4), "little"))
            content = take(int.from_bytes(take(8), "little"))
            entries[path] = (kind, mode, uid, gid, mtime_sec, mtime_nsec,
                             xa, content)
        if off != len(buf):
            raise RuntimeError(f"rb pack: {len(buf) - off} trailing bytes")
        return ops, entries

    def _rb_apply_packed(self, lines, pack):
        """The batched apply: op list and order from the manifest, content
        and metadata from the pack (already in hand from ONE streamed read
        of the synthetic file)."""
        n = 0
        for line in lines:
            f = line.split("\t")
            op, rel = f[1], f[2]
            dst = Path("/") / rel.lstrip("/")
            if op == "delete":
                if os.path.islink(dst) or dst.is_file():
                    dst.unlink()
                elif dst.is_dir():
                    shutil.rmtree(dst)
            elif op in ("file", "symlink", "mkdir"):
                e = pack.get(rel.lstrip("/"))
                if e is None:
                    raise RuntimeError(
                        f"rb pack: manifest op {op} {rel} has no pack entry")
                _kind, mode, uid, gid, sec, nsec, xa, content = e
                mtime_ns = sec * 10 ** 9 + nsec
                if op == "mkdir":
                    dst.mkdir(parents=True, exist_ok=True)
                    os.chmod(dst, mode)
                    os.chown(dst, uid, gid)
                    os.utime(dst, ns=(mtime_ns, mtime_ns))
                    self._rb_xsync_pairs(dst, xa)
                elif op == "file":
                    dst.parent.mkdir(parents=True, exist_ok=True)
                    fd = os.open(dst, os.O_CREAT | os.O_WRONLY | os.O_TRUNC,
                                 0o600)
                    try:
                        view = memoryview(content)
                        while view:
                            view = view[os.write(fd, view):]
                    finally:
                        os.close(fd)
                    os.chmod(dst, mode)
                    os.chown(dst, uid, gid)
                    os.utime(dst, ns=(mtime_ns, mtime_ns))
                    self._rb_xsync_pairs(dst, xa)
                else:  # symlink: content = the target bytes
                    if os.path.lexists(dst):
                        dst.unlink()
                    os.symlink(content, dst)
                    os.lchown(dst, uid, gid)
                    os.utime(dst, ns=(mtime_ns, mtime_ns),
                             follow_symlinks=False)
                    self._rb_xsync_pairs(dst, xa, follow=False)
            else:
                raise RuntimeError(f"rb apply: unknown op {op!r}")
            n += 1
        return n

    def _rb_apply_percp(self, lines):
        """The pre-pack per-op path (fallback when the pack is absent):
        each file/symlink content fetch is its own control-plane round
        trip (lookup+open+read)."""
        cp = Path("/mnt/agentvfs")
        n = 0
        for line in lines:
            f = line.split("\t")
            op, rel = f[1], f[2]
            src = cp / rel.lstrip("/")
            dst = Path("/") / rel.lstrip("/")
            if op == "delete":
                if os.path.islink(dst) or dst.is_file():
                    dst.unlink()
                elif dst.is_dir():
                    shutil.rmtree(dst)
            elif op == "mkdir":
                dst.mkdir(parents=True, exist_ok=True)
                os.chmod(dst, int(f[3], 8))
                os.chown(dst, int(f[4]), int(f[5]))
                self._rb_xsync(dst, f[6] if len(f) > 6 else "")
            elif op == "file":
                dst.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(src, dst)
                self._rb_xsync(dst, f[3] if len(f) > 3 else "")
            elif op == "symlink":
                if os.path.lexists(dst):
                    dst.unlink()
                os.symlink(os.readlink(src), dst)
                os.lchown(dst, int(f[3]), int(f[4]))
                self._rb_xsync(dst, f[5] if len(f) > 5 else "", follow=False)
            else:
                raise RuntimeError(f"rb apply: unknown op {op!r}")
            n += 1
        return n

    def step_think(self, s):
        time.sleep(min(s["seconds"], self.think_cap))
        return 0

    def step_exec(self, s):
        # Completion is the SHELL's exit, never the stdout pipe's EOF. A
        # `nohup srv &` step leaves bash's backgrounded subshell holding the
        # pipe while the server lives; an EOF-waiting reader (the old
        # subprocess.run/PIPE) then burns the whole timeout AFTER every
        # foreground byte arrived (p122 gate-B root cause: requests-1921
        # reset idx-158 printed its curl JSON at ~3 s and still rc=124'd at
        # 180 s — spike + in-situ procdump both show the reparented
        # subshell in do_wait on the immortal server, pipe in hand). The
        # generation envelope (osworld-server's kill) had no EOF wait, so
        # the recorded reference can't pair with one. wait-for-exit +
        # drain-while-waiting reproduces generation semantics; the pipe is
        # drained during the wait so a >64 KiB step can't stall on a full
        # buffer. start_new_session lets the timeout kill the step's whole
        # process group — today's shell-only kill leaks a real hang's
        # foreground children.
        argv = ["bash", "-c", s["command"]]
        exec_env = self.exec_env
        # p128-diag: a heredoc exec runs under strace (%file syscalls only,
        # -tt -f -y) so the guest-side syscall answer at a "created but
        # ENOENT" failure is on record. The trace lands in the run dir and
        # the visibility forensics below append its tail to the exec output.
        # The first use self-tests the injected binary; a broken strace
        # degrades to the plain bash envelope instead of failing the step.
        self._strace_path = None
        if "<<" in s["command"]:
            if getattr(self, "_strace_ok", None) is None:
                try:
                    subprocess.run(["/opt/agentstate/strace-bin/strace",
                                    "--version"], capture_output=True,
                                   env={**self.exec_env,
                                        "LD_LIBRARY_PATH":
                                        "/opt/agentstate/strace-bin"},
                                   timeout=5, check=True)
                    self._strace_ok = True
                except Exception:
                    self._strace_ok = False
                    print("[driver] strace self-test failed; running plain",
                          file=sys.stderr)
            if self._strace_ok:
                _sp = Path(self.run_dir) / f"strace-{s.get('idx', 0)}.log"
                argv = ["/opt/agentstate/strace-bin/strace", "-f", "-tt",
                        "-e", "trace=%file,read,write,readv,writev",
                        "-o", str(_sp), "-s", "128"] + argv
                self._strace_path = _sp
                exec_env = dict(self.exec_env)
                exec_env["LD_LIBRARY_PATH"] = "/opt/agentstate/strace-bin"
        try:
            p = subprocess.Popen(
                argv,
                cwd=s.get("cwd") or self.workspace,
                env=exec_env,
                # DEVNULL: a command reading stdin would otherwise consume
                # the serial-mailbox bytes the driver itself listens on
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                start_new_session=True)
        except OSError as e:
            # missing cwd/interpreter: a failed step, not a dead driver
            # (023: ~/ROBOX exists only after the task's setup ran)
            rc, out = 127, f"spawn failed: {e}\n".encode()
            self._exec_log(self.pc, s["command"], rc, out)
            return rc
        out = bytearray()
        fd = p.stdout.fileno()
        # 180s: generation ran under the osworld-server 60s kill + 3 client
        # retries; the bound here reproduces that ceiling on a stuck command
        deadline = time.monotonic() + 180
        timed_out = False
        while True:
            r, _, _ = select.select([fd], [], [], 0.2)
            if r:
                chunk = os.read(fd, 65536)
                if chunk:
                    out += chunk
                # empty read = EOF (every writer let go) — noted, but the
                # contract is the process exit, not the pipe
            if p.poll() is not None:
                break
            if time.monotonic() > deadline:
                timed_out = True
                try:
                    os.killpg(p.pid, signal.SIGKILL)
                except OSError:
                    pass
                p.wait()
                break
        # post-exit drain: foreground bytes all precede the exit; background
        # stragglers may hold the pipe open forever — never block on them.
        # After a killpg the dead group's fds close, so EOF ends this too.
        drain_end = time.monotonic() + (2.0 if timed_out else 0.5)
        while time.monotonic() < drain_end:
            r, _, _ = select.select([fd], [], [], 0.05)
            if not r:
                continue
            chunk = os.read(fd, 65536)
            if not chunk:
                break
            out += chunk
        p.stdout.close()
        rc = p.returncode
        if timed_out:
            rc = 124
            out += b"\n[driver] timeout 180s\n"
            # p122-diag: a burned timeout means bash's foreground finished
            # but EOF/exit never came — name the holders. Best-effort, all
            # to the exec.log entry (rewind-prone but this cell's last
            # lineage keeps it) and compact: process table (pid/ppid/state/
            # wchan/cmd) + fd targets of shell/python tasks + the step's
            # background server log tail when the trajectory leaves one.
            try:
                import glob as _glob
                out += b"\n[driver] timeout-procdump:\n"
                for _st in sorted(_glob.glob("/proc/[0-9]*/stat"),
                                  key=lambda p: int(p.split("/")[2])):
                    try:
                        _pid = int(_st.split("/")[2])
                        _s = open(_st).read()
                        _comm = _s[_s.index("(") + 1:_s.rindex(")")]
                        if _comm in ("kthreadd",) or _pid == 2:
                            continue
                        _rest = _s[_s.rindex(")") + 2:].split()
                        if _rest[1] == "2":
                            continue  # kernel threads
                        _wl = open(f"/proc/{_pid}/wchan").read().strip()
                        _cl = open(f"/proc/{_pid}/cmdline", "rb").read() \
                            .replace(b"\0", b" ").decode(errors="replace")[:110]
                        out += (f"  pid={_pid} ppid={_rest[1]} comm={_comm} "
                                f"state={_rest[0]} wchan={_wl} cmd={_cl}\n"
                                ).encode()
                        if _comm in ("bash", "python", "python3"):
                            for _fd in sorted(
                                    _glob.glob(f"/proc/{_pid}/fd/*"),
                                    key=lambda p: int(p.rsplit("/", 1)[1])):
                                try:
                                    out += (f"    fd {os.path.basename(_fd)}"
                                            f" -> {os.readlink(_fd)}\n"
                                            ).encode()
                                except OSError:
                                    pass
                    except OSError:
                        continue
                try:
                    out += (b"\n[driver] /tmp/httpbin.log tail:\n"
                            + Path("/tmp/httpbin.log").read_bytes()[-4096:])
                except OSError:
                    pass
            except Exception as _de:  # noqa: BLE001 — diagnostics never fail the step
                out += f"\n[driver] procdump failed: {_de}\n".encode()
        # p128-diag: a heredoc-creating exec whose consumer then reports the
        # file missing ("Module not found '<path>'") gets an in-guest
        # visibility ladder appended: lookup view, readdir view, post-sync,
        # past-TTL, and post-drop_caches (the guest-cache vs daemon split).
        # Record-only; never changes the step's rc.
        if rc != 0 and "<<" in s["command"] and b"Module not found '" in out:
            try:
                import re as _re
                _m = _re.search(rb"Module not found '([^']+)'", out)
                if _m is not None:
                    _f = _m.group(1).decode(errors="replace")
                    _snip = (
                        f"F={_f!r}\n"
                        'echo "FORENSICS-BEGIN $F"\n'
                        'stat -c "stat-now: %s bytes" "$F" 2>&1 | head -1\n'
                        'D=$(dirname "$F"); B=$(basename "$F")\n'
                        'echo "parent-listing-hit: $(ls "$D" 2>/dev/null | grep -c "^${B}$")"\n'
                        'sync\n'
                        'stat -c "stat-post-sync: %s bytes" "$F" 2>&1 | head -1\n'
                        'sleep 1.2\n'
                        'stat -c "stat-past-ttl: %s bytes" "$F" 2>&1 | head -1\n'
                        'echo 2 > /proc/sys/vm/drop_caches 2>/dev/null\n'
                        'stat -c "stat-post-dropcaches: %s bytes" "$F" 2>&1 | head -1\n'
                        'echo "FORENSICS-END"\n')
                    _f2 = subprocess.run(["bash", "-c", _snip],
                                         capture_output=True, timeout=15)
                    out += b"\n[driver] visibility forensics:\n" + _f2.stdout \
                        + _f2.stderr
                    if self._strace_path and self._strace_path.exists():
                        _t = self._strace_path.read_bytes()
                        out += (b"\n[driver] strace tail:\n"
                                + b"\n".join(_t.splitlines()[-80:]) + b"\n")
                        # the create/write half of the story sits far above
                        # the tail: every line touching the named file,
                        # from the top
                        import re as _re2
                        _name = _re2.escape(_m.group(1).decode(
                            errors="replace").rsplit("/", 1)[-1])
                        _hits = [l for l in _t.splitlines()
                                 if _re2.search(_name.encode(), l)]
                        out += (b"\n[driver] strace needle lines:\n"
                                + b"\n".join(_hits[:120]) + b"\n")
            except Exception as _de:  # noqa: BLE001 — diagnostics never fail the step
                out += f"\n[driver] visibility forensics failed: {_de}\n".encode()
        self._exec_log(self.pc, s["command"], rc, out)
        return rc

    def step_capture(self, s):
        p = Path(s["path"])
        if not p.is_absolute():
            p = Path(self.workspace) / p
        out = self.run_dir / "edit-preimages"
        out.mkdir(parents=True, exist_ok=True)
        try:
            content = p.read_bytes()
        except OSError as error:
            print(f"capture edit preimage {p}: {error}", file=sys.stderr)
            return 1
        orig = s["orig"]
        (out / f"orig-{orig}.bin").write_bytes(content)
        (out / f"orig-{orig}.json").write_text(json.dumps({
            "orig": orig,
            "path": s["path"],
            "sha256": hashlib.sha256(content).hexdigest(),
        }))
        return 0

    def step_write(self, s):
        p = Path(s["path"])
        if not p.is_absolute():
            p = Path(self.workspace) / p
        if "content" not in s and "content_b64" not in s:
            # osworld-gen: over-budget write, content not captured
            print(f"write: {p}: content_ref null (not captured), skipping",
                  file=sys.stderr)
            return 0
        p.parent.mkdir(parents=True, exist_ok=True)
        if "content_b64" in s:
            p.write_bytes(base64.b64decode(s["content_b64"]))
        else:
            p.write_text(s["content"])
        return 0

    def step_edit(self, s):
        p = Path(s["path"])
        if not p.is_absolute():
            p = Path(self.workspace) / p
        if "edits" not in s and "unified_diff" not in s:
            # v2 trace-sourced edit: a fanotify-observed change carrying only
            # old/new sha256, no replayable content — the exec step that
            # caused it replays the change itself. Same skip as the write
            # path's content_ref-null case, and before the read: the target
            # may not exist at all (its creator diverged offline).
            print(f"edit: {p}: trace-observed, content not captured, skipping",
                  file=sys.stderr)
            return 0
        try:
            old = p.read_bytes()
        except OSError as e:
            # missing target = replay divergence (e.g. the command that
            # created the file at generation diverged offline), never a crash
            print(f"edit: {p}: {e}", file=sys.stderr)
            return 1
        if "unified_diff" in s:
            # osworld-gen edits: GUI-origin file changes as unified diffs
            text = old.decode("utf-8", "surrogateescape")
            try:
                new = apply_unified_diff(text, s["unified_diff"])
            except ValueError as e:
                print(f"edit: unified_diff failed on {p}: {e}", file=sys.stderr)
                return 1
            p.write_bytes(new.encode("utf-8", "surrogateescape"))
            return 0
        text = old.decode("utf-8", "surrogateescape")
        for e in s["edits"]:
            old, new = e["oldText"], e["newText"]
            n = text.count(old)
            if n != 1:
                print(f"edit: oldText x{n} in {p} (want exactly 1)",
                      file=sys.stderr)
                return 1
            text = text.replace(old, new, 1)
        p.write_bytes(text.encode("utf-8", "surrogateescape"))
        return 0

    # --------------------------------------- osworld-gen step kinds (Phase OSW)
    def step_marker(self, s):
        self.phase = s["phase"]
        print(f"PHASE {s['phase']}", file=sys.stderr)
        return 0

    @staticmethod
    def _gui_python():
        # OSWorld image: pyautogui lives in the osworld-server venv, not the
        # system python — AGENTSTATE_GUI_PYTHON overrides (the desktop
        # guest-init exports the venv interpreter)
        return os.environ.get("AGENTSTATE_GUI_PYTHON", "python3")

    def _gui_check(self):
        """auto mode: exec gui steps iff a display + pyautogui are usable."""
        if self._gui_usable is not None:
            return self._gui_usable
        if self.gui_mode == "skip":
            self._gui_usable = False
            return False
        env = self._gui_env()
        try:
            r = subprocess.run([self._gui_python(), "-c", "import pyautogui"],
                               env=env, capture_output=True, timeout=20)
            self._gui_usable = r.returncode == 0
            if not self._gui_usable:
                print(f"gui check failed: {r.stderr.strip()[-200:]}",
                      file=sys.stderr)
        except (OSError, subprocess.TimeoutExpired):
            self._gui_usable = False
        print(f"gui steps: {'exec' if self._gui_usable else 'skip'}",
              file=sys.stderr)
        return self._gui_usable

    @staticmethod
    def _gui_env():
        env = dict(os.environ)
        env.setdefault("DISPLAY", ":0")
        xauth = Path("/home/user/.Xauthority")
        if "XAUTHORITY" not in env and xauth.exists():
            env["XAUTHORITY"] = str(xauth)
        return env

    def step_gui(self, s):
        """Replay one recorded pyautogui action in-guest. Quasi-deterministic
        by nature; failures are logged and replay continues (rc recorded)."""
        code = s.get("action") or ""
        if not isinstance(code, str) or self.gui_mode == "skip" \
                or not self._gui_check():
            return 0
        if code in ("DONE", "WAIT", "FAIL"):
            return 0
        timeout = max(self.gui_timeout,
                      int((s.get("orig_duration_s") or 0) * 3) + 10)
        try:
            r = subprocess.run([self._gui_python(), "-c", code],
                               env=self._gui_env(),
                               capture_output=True, text=True, timeout=timeout)
            rc = r.returncode
            if rc != 0:
                print(f"gui step {s.get('step')}: rc={rc} "
                      f"stderr={r.stderr.strip()[-160:]}", file=sys.stderr)
        except subprocess.TimeoutExpired:
            print(f"gui step {s.get('step')}: TIMEOUT {timeout}s",
                  file=sys.stderr)
            rc = 124
        self._gui_verify(s)
        return rc

    def _gui_verify(self, s):
        """Best-effort divergence check: mean abs pixel diff vs the recorded
        screenshot (needs --gui-verify-dir + PIL in the guest)."""
        ref = s.get("screenshot_file")
        if not self.gui_verify_dir or not ref:
            return
        ref_path = self.gui_verify_dir / ref
        if not ref_path.exists():
            return
        try:
            import io
            import pyautogui
            from PIL import Image, ImageChops
            cur = pyautogui.screenshot()
            want = Image.open(ref_path).convert("RGB")
            got = cur.convert("RGB").resize(want.size)
            diff = ImageChops.difference(want, got)
            h = diff.convert("L").histogram()
            mean = sum(i * n for i, n in enumerate(h)) / (want.size[0] * want.size[1])
            print(f"GUI-VERIFY step={s.get('step')} mean_abs_diff={mean:.1f}",
                  file=sys.stderr)
        except Exception as e:  # noqa: BLE001 — verify is advisory
            print(f"GUI-VERIFY step={s.get('step')}: unavailable ({e})",
                  file=sys.stderr)

    def step_read(self, s):
        """Re-issue recorded read pressure: stream the file s['count'] times.
        Missing files are recorded rc=1 (quasi-deterministic GUI replay may
        legitimately diverge) but never stop the run.
        Trace-sourced reads ({"source":"trace"} from the fs tracer) are the
        I/O RECORD of a command that replays its own reads anyway: skipped
        by default, re-enabled with AGENTSTATE_TRACE_READS=1 (e.g. when the
        trace is the only source of the read workload)."""
        if s.get("source") == "trace" and os.environ.get("AGENTSTATE_TRACE_READS") != "1":
            return 0
        p = Path(s["path"])
        count = s.get("count", 1)
        try:
            for _ in range(count):
                with open(p, "rb") as f:
                    while f.read(1 << 20):
                        pass
        except OSError as e:
            print(f"read: {p}: {e}", file=sys.stderr)
            return 1
        return 0

    # ------------------------------- automationbench-gen kind (heap state)
    # The step_gui pattern extended to a HEAP-STATE workload: the replayed
    # effect lives in a separate python process's memory (the episode world
    # — a pydantic object graph), not the fs. The driver talks JSONL to the
    # serve mode of /opt/agentstate/ab_playback.py (baked by
    # fc_fixture_automationbench.sh); the helper mirrors the runner's
    # tool-dispatch path (update_tool_args {}-normalization + world
    # injection, error observations instead of crashes). Because the world
    # lives in the helper's heap, a VM checkpoint/rollback/fork captures it
    # with the guest's RAM snapshot — the memsnap path this family exists
    # to exercise (quiescent verb points keep the pipe empty and the helper
    # idle at capture time, so a restore rewinds driver and world together).
    AB_HELPER = "/opt/agentstate/ab_playback.py"
    AB_EVAL_TOOL = "__ab_eval__"

    @staticmethod
    def _ab_python():
        # the fixture image's uv venv python (automationbench + deps);
        # system python3 is the fallback for host-side tests
        return os.environ.get("AGENTSTATE_AB_PYTHON", "python3")

    def _ab_task(self):
        """The episode's task id: baked per-task by the fixture (guest-init
        exports it from /opt/agentstate/ab-task) or passed by the adapter
        (docker/agentenv arms). Loud when absent — without it the helper
        cannot even find the task def."""
        task = os.environ.get("AGENTSTATE_AB_TASK")
        if not task:
            print("toolcall: AGENTSTATE_AB_TASK is unset — the adapter/"
                  "guest-init must name the task (task-def lookup key)",
                  file=sys.stderr)
        return task

    def _ab_helper(self):
        """The long-lived playback process; started lazily at the first
        toolcall step. The helper checks imports + task defs at startup, so
        a broken environment dies BEFORE the ready line — surfaced here as
        a loud rc instead of a silent no-op."""
        if self._ab_proc is not None:
            return self._ab_proc
        helper = Path(os.environ.get("AGENTSTATE_AB_HELPER", self.AB_HELPER))
        if not helper.exists():
            print(f"toolcall: helper missing: {helper} (baked by the "
                  f"fixture; AGENTSTATE_AB_HELPER overrides)", file=sys.stderr)
            return None
        try:
            proc = subprocess.Popen(
                [self._ab_python(), str(helper), "serve"],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                # helper stderr rides the driver's stderr (driver.log /
                # serial console): import/task-def failures stay visible
                stderr=None,
                env=self.exec_env)
        except OSError as e:
            print(f"toolcall: helper spawn failed: {e}", file=sys.stderr)
            return None
        try:
            ready = None
            r, _, _ = select.select([proc.stdout], [], [], 120)
            if r:
                ready = json.loads(proc.stdout.readline())
        except (OSError, json.JSONDecodeError, ValueError):
            ready = None
        if not ready or not ready.get("ok"):
            print(f"toolcall: helper never became ready "
                  f"(startup import/task-def failure — see its stderr above)",
                  file=sys.stderr)
            proc.kill()
            return None
        self._ab_proc = proc
        return proc

    def _ab_request(self, req, timeout=120):
        """One JSONL round trip with the helper; None on any transport
        failure (caller records rc 2 and resets the process)."""
        proc = self._ab_helper()
        if proc is None:
            return None
        try:
            proc.stdin.write((json.dumps(req) + "\n").encode())
            proc.stdin.flush()
            r, _, _ = select.select([proc.stdout], [], [], timeout)
            if not r:
                print(f"toolcall: helper timeout {timeout}s "
                      f"(op {req.get('op')})", file=sys.stderr)
                proc.kill()
                return None
            return json.loads(proc.stdout.readline())
        except (OSError, ValueError) as e:
            print(f"toolcall: helper transport failed: {e}", file=sys.stderr)
            proc.kill()
            return None

    def _tool_log(self, idx, tool, rc, out):
        """Append one toolcall step's observation to run/tool.log (same
        forensics role as exec.log: open/append/close per entry)."""
        entry = (f"=== toolcall idx={idx} orig={self.steps[idx].get('orig')} "
                 f"lineage={self.lineage} rc={rc} tool={tool}\n")
        try:
            with open(self.run_dir / "tool.log", "ab") as fh:
                fh.write(entry.encode())
                fh.write(out[-262144:])
                if not out.endswith(b"\n"):
                    fh.write(b"\n")
        except OSError as e:
            print(f"tool.log write failed: {e}", file=sys.stderr)

    def step_toolcall(self, s):
        """Replay one recorded tool call against the in-guest episode world.
        rc contract: 0 = dispatched — a gen-faithful tool error IS the
        observation, rc 0 (the agent saw it and continued), and that
        includes unknown-tool names: verifiers' tool_map KeyError became
        the observation 'name' at gen time, so the helper reproduces
        exactly that with no mutation; 2 = broken replay environment
        (helper/import/task def); 3 = malformed request (replay-side
        bug); the trailing __ab_eval__ step runs the task's rubric in-guest
        and writes <run-dir>/ab-eval.json — its rc is the strict pass/fail
        (deterministic world ⇒ same calls ⇒ same score on every arm; a
        broken restore shows up as a cross-arm rc mismatch). Steps may
        carry "gen_ids": the runtime ids their generation observation
        minted — forwarded so the helper can re-mint them against a fresh
        world (id-coupled trajectories; see ab_playback's docstring).
        Steps flagged "_bad_arguments" are NOT dispatched: at gen time the
        runner could not parse the arguments, never executed the call, and
        answered an error observation — skipping reproduces exactly that
        (no mutation); the step's recorded observation is the I/O log."""
        if s.get("_bad_arguments"):
            self._tool_log(self.pc, s.get("tool") or "<bad-arguments>", 0,
                           (s.get("observation") or "").encode(
                               errors="replace"))
            return 0
        task = self._ab_task()
        if not task:
            return 2
        tool = s.get("tool") or ""
        resp = self._ab_request({"op": "call", "task": task, "tool": tool,
                                 "args": s.get("args") or {},
                                 "gen_ids": s.get("gen_ids"),
                                 "out": str(self.run_dir / "ab-eval.json")})
        if resp is None:
            self._ab_proc = None
            return 2
        rc = resp.get("rc", 2)
        if not resp.get("ok") and rc == 2:
            self._ab_proc = None
        if tool == self.AB_EVAL_TOOL:
            ev = resp.get("eval") or {}
            print(f"AB-EVAL task={task} partial_credit="
                  f"{ev.get('partial_credit')} passed={ev.get('passed')} "
                  f"world_sha256={str(ev.get('world_sha256'))[:16]}",
                  file=sys.stderr, flush=True)
            self._tool_log(self.pc, tool, rc,
                           json.dumps(ev, indent=2).encode(errors="replace"))
            return rc
        obs = resp.get("obs") or ""
        if resp.get("error"):
            print(f"toolcall {tool}: tool-error observation (gen-faithful): "
                  f"{obs[:160]}", file=sys.stderr)
        self._tool_log(self.pc, tool, rc, obs.encode(errors="replace"))
        return rc

    def probe_atomicity_write(self, s):
        unit = hashlib.sha256(s.get("tag", "probe").encode()).hexdigest().encode() + b"\n"
        content = (unit * (s["bytes"] // len(unit) + 1))[: s["bytes"]]
        p = Path(s["file"])
        p.parent.mkdir(parents=True, exist_ok=True)
        fd = os.open(p, os.O_CREAT | os.O_RDWR | os.O_TRUNC, 0o644)
        os.write(fd, content)
        os.fsync(fd)  # durable bytes before the checkpoint boundary (Tier 2)
        self.probe_fds[s["file"]] = fd  # held open across the checkpoint
        self.probe_expect[s["file"]] = content
        return 0

    def probe_atomicity_verify(self, s):
        content = self.probe_expect[s["file"]]
        fd = self.probe_fds[s["file"]]
        os.lseek(fd, 0, os.SEEK_SET)
        # A fs-layer switch (branch create/abort) may invalidate the held
        # fd — a clean failure (EIO/ENOENT/ESTALE) is a recorded narrowing,
        # not a pairing violation; a wrong-bytes read is.
        try:
            held = os.read(fd, len(content) + 1)
            held_state = "ok" if held == content else "MISMATCH"
        except OSError as e:
            held_state = f"clean-fail:{e.errno}"
        fresh = Path(s["file"]).read_bytes()
        fresh_ok = fresh == content
        if not fresh_ok:
            # Gate-5 envelope: within the attr/data window a fresh read can
            # observe content behind the old size; it converges at expiry
            time.sleep(1.2)
            fresh = Path(s["file"]).read_bytes()
            fresh_ok = fresh == content
        print(f"probe atomicity-verify {s['file']}: held={held_state} fresh_ok={fresh_ok}",
              file=sys.stderr)
        if not fresh_ok:
            # diagnostic: show what each side actually sees
            print(f"probe expect[:32]={content[:32].hex()}", file=sys.stderr)
            print(f"probe fresh[:32]={fresh[:32].hex()}", file=sys.stderr)
        try:
            os.close(fd)
        except OSError as e:
            # a flush failure at close on an fsync'd file is a recorded
            # narrowing (vendored-daemon anomaly), not a pairing violation
            held_state = f"close-fail:{e.errno}"
            print(f"probe close failed: {e}", file=sys.stderr)
        del self.probe_fds[s["file"]]
        if held_state == "MISMATCH" or not fresh_ok:
            return 2
        if held_state.startswith(("clean-fail", "close-fail")):
            return 5
        return 0

    # ------------------------------------------------- coverage probes
    # One deterministic file per covered path (/tmp, conda env, /root).
    # Expected bytes derive from (tag, path) only — no driver memory, so a
    # restored lineage can verify state it never saw written.
    def _cov_files(self, tag):
        return [f"/tmp/agentstate-cov-{tag}.bin",
                f"{self.conda_root}/agentstate-cov-{tag}.marker",
                f"/root/agentstate-cov-{tag}.marker"]

    @staticmethod
    def _cov_bytes(tag, path):
        unit = hashlib.sha256(f"{tag}:{path}".encode()).hexdigest().encode() + b"\n"
        return (unit * (1024 // len(unit) + 1))[:1024]

    def _cov_emit(self, name, tag, **kw):
        print(f"COVERAGE-PROBE {json.dumps({'name': name, 'tag': tag, **kw})}",
              file=sys.stderr)

    def probe_coverage_write(self, s):
        tag = s["tag"]
        files = []
        for p in self._cov_files(tag):
            q = Path(p)
            q.parent.mkdir(parents=True, exist_ok=True)
            q.write_bytes(self._cov_bytes(tag, p))
            files.append(p)
        self._cov_emit("coverage-write", tag, files=files, ok=True)
        return 0

    def probe_coverage_verify(self, s):
        tag, expect = s["tag"], s["expect"]
        bad = 0
        for p in self._cov_files(tag):
            q = Path(p)
            if expect == "present":
                ok = q.exists() and q.read_bytes() == self._cov_bytes(tag, p)
                observed = ("ok" if ok else
                            "absent" if not q.exists() else "wrong-bytes")
            else:  # absent
                ok = not q.exists()
                observed = "absent" if ok else "present"
            bad += 0 if ok else 1
            self._cov_emit("coverage-verify", tag, path=p, expect=expect,
                           observed=observed, ok=ok)
        return 0 if bad == 0 else 2

    # --------------------------------------------------- runtime probes
    def probe_ticker_start(self, s):
        """Spawn a DETACHED ticker appending a counter line every 0.5s.
        The wrapper exits at once; setsid + orphaning reparent the ticker
        to init — outside the driver's process tree, so a criu dump of the
        driver does NOT capture it (the honest `cmd &` case; a direct
        child would be dumped and restored)."""
        tag = s["tag"]
        log = f"/tmp/agentstate-ticker-{tag}.log"
        subprocess.run(
            ["bash", "-c",
             # `;` not `&&`: only the setsid ticker is backgrounded — the
             # log file exists before this step returns
             f": > {log}; setsid bash -c 'i=0; while :; do"
             f" echo $i >> {log}; i=$((i+1)); sleep 0.5; done'"
             f" </dev/null >/dev/null 2>&1 &"],
            cwd="/", check=False,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self._cov_emit("ticker-start", tag, log=log, ok=True)
        return 0

    def probe_ticker_verify(self, s):
        """Two rollback envelopes, one probe. VM-RESTORE (lin:restoreN — the
        guest's RAM rewinds to the checkpoint instant):
          expect=alive: process present AND log present, sequential from 0,
            and still growing (a live writer to a detached inode — fs rolled
            back under a surviving process — shows as present-but-static; a
            counter jump shows the process outlived the state).
          expect=dead: process gone AND log gone.
        IN-PLACE (lin:inplaceN — Phase 37; the VM and every process ride
        through, only the fs rewinds): annotate emits expect_inplace for
        the reset shape's rollback verifies, resolved here against the
        rollback's mode:
          survived (pre-checkpoint ticker): the process LIVES and its log
            is back, rewound to the checkpoint-time prefix — first line
            "0" (or empty: the checkpoint can catch the log before the
            first tick), still growing (the per-echo `>>` re-opens the
            restored file). seq is NOT asserted: the process's counter
            continues from where it had got to — the skip past the prefix
            (recorded in vals) IS the continuity signature.
          orphaned (post-checkpoint ticker): the process LIVES (continuity
            is the in-place promise) but its log was deleted by the
            rollback — absent, or reborn on the next tick with a first
            line past 0 (the live counter; a seq-from-0 log would mean the
            delete never happened)."""
        tag = s["tag"]
        expect = s["expect"]
        if self._rb_inplace and s.get("expect_inplace"):
            expect = s["expect_inplace"]
        log = f"/tmp/agentstate-ticker-{tag}.log"
        proc = proc_has(f"[a]gentstate-ticker-{tag}[.]log")
        p = Path(log)
        # bytes, not text: the Phase-39 rewound-log NUL-hole class (an
        # in-place rollback + a stale-offset append zero-extends the gap)
        # is invisible to line parsing — an interior "\x00" run between the
        # rewound prefix and the post-swap ticks would PASS the survived
        # checks below (first line "0", still growing). The byte scan must
        # CONVERGE like the atomicity probe's 1.2 s re-check: at the
        # rollback instant the guest's i_size is still stale, and the
        # kernel zero-pads a read up to it (the Gate-5 staleness envelope
        # on the READ side — measured: st_size=65 stale, =8 one second
        # later). Only NULs that PERSIST past the attr window are a genuine
        # daemon-side hole.
        raw = p.read_bytes() if p.exists() else None
        lines = raw.decode(errors="replace").splitlines() if raw is not None else None
        nul = raw is not None and b"\x00" in raw
        if nul and expect in ("alive", "survived"):
            # converge past the guest's worst-case revalidation
            # (entry_timeout + the writer's use interval, ~2 s on the 0.5 s
            # ticker; 5 s poll budget): a stale i_size zero-pads every read
            # transiently (the Gate-5 read-side envelope — the guest's
            # page re-faults contiguous and the padding self-heals AT
            # revalidation; measured nuldiag: st_size 65 stale, =8 one
            # second later). Only NULs that PERSIST are a genuine
            # daemon-side hole.
            for _ in range(10):
                time.sleep(0.5)
                raw = p.read_bytes()
                if b"\x00" not in raw:
                    break
            lines = raw.decode(errors="replace").splitlines()
            nul = b"\x00" in raw
        seq = lines is not None and lines == [str(i) for i in range(len(lines))]
        growing = None
        if expect in ("alive", "survived") and proc and lines is not None:
            n0 = len(lines)
            time.sleep(1.2)
            growing = len(p.read_text().splitlines()) > n0
        if expect == "alive":
            ok = (proc and lines is not None and seq and bool(growing)
                  and not nul)
        elif expect == "survived":
            ok = (proc and lines is not None
                  and (not lines or lines[0] == "0") and bool(growing)
                  and not nul)
        elif expect == "orphaned":
            ok = proc and (lines is None or not lines or lines[0] != "0")
        else:  # dead
            ok = (not proc) and lines is None
        # the actual values pin the failure mechanism (a duplicated tick
        # [.., k, k] = an in-flight write applied on both sides of the
        # restore; a gap [.., k, k+2] = the fs behind the process; an
        # in-place survivor's [0, .., k<m] continuation = the counter
        # outliving its log's rewind; nul=True = the Phase-39 hole class)
        vals = None if lines is None else ",".join(
            lines[:3] + (["…", lines[-1]] if len(lines) > 4 else lines[3:]))
        self._cov_emit("ticker-verify", tag, expect=expect, proc=proc,
                       file=("absent" if lines is None else
                             f"{len(lines)}L seq={seq} growing={growing} nul={nul}"),
                       vals=vals,
                       ok=ok)
        return 0 if ok else 2

    def _fork_children(self, res, fork_pc):
        """CRIU-baseline fork: self-fork N children, each on its own fs
        view (private mount namespace), replaying fork_len steps then
        exiting. go payload: {"fork_children": N, "fork_len": L,
        "child_views": [view, ...], "fork_label": ..., "cov_tag": ...}.
        A view is either a path str (bound at /testbed, legacy) or a
        {target: source} dict bound per entry (full-fs coverage).
        The git-criu arm additionally sends "child_main_binds":
        [[child_path, parent_path], ...] — parent repos re-exported inside
        the child ns so dangling worktree .git pointers can be repaired
        (_repair_worktree_links). Other arms omit it → no repair."""
        n = res["fork_children"]
        views = res.get("child_views", [])
        self.fork_tag = res.get("fork_label", "")
        self.fork_cov_tag = res.get("cov_tag", "")
        self.child_main_binds = res.get("child_main_binds") or []
        for idx in range(n):
            pid = os.fork()
            if pid == 0:
                try:
                    self._child_main(idx + 1, views[idx] if idx < len(views) else None,
                                     res.get("fork_len", 12), fork_pc)
                finally:
                    os._exit(0)

    def _repair_worktree_links(self, view, main_binds, stem):
        """git-criu fork repair: a linked worktree's .git is a pointer
        FILE holding the PARENT's absolute gitdir path (e.g.
        /testbed/.git/worktrees/tbN). In the child /testbed IS the
        worktree, so the pointer resolves under the worktree's own .git
        file and dangles — every child git command died rc=128 in v6.
        With the main repo re-exported at main_binds' child path, rewrite
        the pointer's prefix to the child-visible one; the admin dir's
        commondir (../..) then resolves to the main .git through the
        re-export (verified with git 2.51: log/status/diff/branch all OK
        in the child). Only the per-child pointer file is rewritten — the
        shared admin dir's gitdir file still names the parent-side
        worktree path, so the parent's worktree list/prune are unaffected.
        Ref caveat: children resolve refs through the main repo's SHARED
        namespace (fine for these read-only-git suffixes; a ref-writing
        child step would be visible to parent and siblings)."""
        targets = list(view) if isinstance(view, dict) else ["/testbed"]
        for target in targets:
            gitfile = Path(target) / ".git"
            try:
                if not gitfile.is_file():
                    continue  # real dir (main repo) or no repo here
                text = gitfile.read_text().strip()
            except OSError:
                continue
            if not text.startswith("gitdir: "):
                continue
            gitdir = text[len("gitdir: "):]
            if os.path.isdir(gitdir):
                continue  # resolves already (rootfs worktree via /.git)
            for child_path, parent_path in main_binds:
                prefix = parent_path.rstrip("/") + "/.git/"
                if gitdir.startswith(prefix):
                    new = child_path + "/.git/" + gitdir[len(prefix):]
                    try:
                        gitfile.write_text(f"gitdir: {new}\n")
                        print(f"{stem}: repaired worktree link {target}: "
                              f"{gitdir} -> {new}", file=sys.stderr)
                    except OSError as e:
                        print(f"{stem}: worktree link repair failed at "
                              f"{target}: {e}", file=sys.stderr)
                    break

    def _child_main(self, idx, view, fork_len, fork_pc):
        import ctypes
        tag = getattr(self, "fork_tag", "")
        stem = f"child-{tag}-{idx}" if tag else f"child-{idx}"
        self.lineage = stem
        if view:
            libc = ctypes.CDLL(None, use_errno=True)
            if libc.unshare(0x00020000) != 0:  # CLONE_NEWNS
                print(f"child {idx}: unshare failed errno={ctypes.get_errno()}",
                      file=sys.stderr)
            else:
                # git-criu only (payload-gated): re-export the parent repos
                # BEFORE the view binds hide them (/testbed is over-mounted
                # with the child's worktree; the / repo's /.git is never
                # hidden — only rootfs-worktree subdirs are bound)
                main_binds = getattr(self, "child_main_binds", [])
                for child_path, parent_path in main_binds:
                    subprocess.run(["mkdir", "-p", child_path], check=False)
                    subprocess.run(["mount", "--bind", parent_path, child_path],
                                   check=False)
                binds = view.items() if isinstance(view, dict) else [("/testbed", view)]
                for target, src in binds:
                    subprocess.run(["mount", "--bind", src, target], check=False)
                if main_binds:
                    self._repair_worktree_links(view, main_binds, stem)
        done = 0
        pc = fork_pc + 1
        while done < fork_len and pc < len(self.steps):
            self.pc = pc  # step_exec records exec.log entries via self.pc
            s = self.steps[pc]
            kind = s["kind"]
            rc = 0
            if kind == "exec":
                rc = self.step_exec(s)
            elif kind == "write":
                rc = self.step_write(s)
            elif kind == "edit":
                rc = self.step_edit(s)
            elif kind == "read":
                rc = self.step_read(s)
            elif kind == "marker":
                rc = self.step_marker(s)
            elif kind == "gui":
                rc = 0  # children share one display; parent drives the GUI
            elif kind == "toolcall":
                # children share the parent's helper PROCESS — an os.fork
                # cannot copy a separate world. Heap-state forks ride the
                # fc arm's VM-level fork (fork_len mode resumes this same
                # run() loop against the forked helper+world), never this
                # criu-style child path.
                rc = 0
            self.log(pc, kind, f"child{idx}:{s.get('command', s.get('path', ''))[:60]}",
                     time.time(), 0.0, rc)
            done += 1
            pc += 1
        with open(self.run_dir / f"{stem}-log.csv", "w", newline="") as f:
            w = csv.writer(f)
            w.writerow(["idx", "orig", "lineage", "kind", "detail",
                        "started", "dur_s", "rc"])
            w.writerows(self.log_rows)
        # per-child workspace hash: proves every child started from the same
        # base. Exact path, not an rglob: on branchfs views the FUSE root
        # exposes @<branch> selector dirs, and an rglob would sum every
        # branch's copy of the probe file (measured: it did).
        h = hashlib.sha256()
        probe = Path("/testbed/agentstate-probe.bin")
        if probe.exists():
            h.update(probe.read_bytes())
        # coverage inheritance: hash the pre-checkpoint coverage files the
        # child can see (absent paths recorded as null)
        cov = {}
        cov_tag = getattr(self, "fork_cov_tag", "")
        if cov_tag:
            for p in self._cov_files(f"{cov_tag}-pre"):
                q = Path(p)
                cov[p] = hashlib.sha256(q.read_bytes()).hexdigest()[:12] \
                    if q.exists() else None
        (self.run_dir / f"{stem}.json").write_text(json.dumps(
            {"idx": idx, "view": view, "steps": done, "probe_sha": h.hexdigest(),
             "cov": cov}))

    def run(self):
        while self.pc < len(self.steps):
            i = self.pc
            s = self.steps[i]
            kind = s["kind"]
            if (getattr(self, "fork_remaining", None) is not None
                    and kind in ("probe", "verb")):
                self.pc += 1
                continue
            t0 = time.time()
            rc = 0
            detail = ""
            if kind == "think":
                rc = self.step_think(s)
                detail = f"{s['seconds']}s"
            elif kind == "exec":
                # Phase 16: census begin/end pair around the exec step,
                # same idx/orig the log row records; finally closes the
                # pair even when the step fails (verb/probe/think are not
                # workload — no markers there)
                orig = s.get("orig")
                self._census_marker(f"begin {i}:{orig}")
                try:
                    rc = self.step_exec(s)
                finally:
                    self._census_marker(f"end {i}:{orig}")
                detail = s["command"][:80]
            elif kind == "capture":
                rc = self.step_capture(s)
                detail = s["path"]
            elif kind == "write":
                rc = self.step_write(s)
                detail = s["path"]
            elif kind == "edit":
                rc = self.step_edit(s)
                detail = s["path"]
            elif kind == "marker":
                rc = self.step_marker(s)
                detail = s["phase"]
            elif kind == "gui":
                rc = self.step_gui(s)
                detail = f"step{s.get('step')} {str(s.get('action'))[:60]}"
            elif kind == "read":
                rc = self.step_read(s)
                detail = f"{s['path']} x{s.get('count', 1)}"
            elif kind == "toolcall":
                rc = self.step_toolcall(s)
                detail = f"{s.get('tool')} {str(s.get('args'))[:60]}"
            elif kind == "verb":
                verb = s["verb"]
                extra = {k: v for k, v in s.items() if k not in ("kind", "verb")}
                res = self.wait_go(verb, extra)
                detail = f"{verb} {s.get('label', '')}"
                rc = 0 if res.get("ok", True) else 3
                # fork handling FIRST: both a parent self-forking children
                # and an FC child resuming in fork-mode must apply before
                # the resume jump's continue skips them
                if verb == "fork" and res.get("fork_children"):
                    self._fork_children(res, i)
                elif res.get("fork_len"):
                    self.fork_remaining = res["fork_len"]
                    print(f"driver fork-mode: replay {self.fork_remaining} steps",
                          file=sys.stderr)
                # A rollback handler may redirect the pc (CRIU-restored
                # drivers land back at the checkpoint's pc; the annotation
                # names where replay continues)
                resume = res.get("resume_step") or (
                    s["resume_step"] if verb == "rollback" and "resume_step" in s
                    else None)
                if resume is not None:
                    self.pc = resume
                    # a rollback handler names the new lineage in the go
                    # payload (restore1, restore2, ...); memory-restored
                    # drivers otherwise can't tell their lineages apart
                    self.lineage = res.get("lineage", self.lineage)
                    self.log(i, kind, detail, t0, time.time() - t0, rc)
                    continue
            elif kind == "probe":
                if s["name"] == "atomicity-write":
                    rc = self.probe_atomicity_write(s)
                elif s["name"] == "atomicity-verify":
                    rc = self.probe_atomicity_verify(s)
                elif s["name"] == "coverage-write":
                    rc = self.probe_coverage_write(s)
                elif s["name"] == "coverage-verify":
                    rc = self.probe_coverage_verify(s)
                elif s["name"] == "ticker-start":
                    rc = self.probe_ticker_start(s)
                elif s["name"] == "ticker-verify":
                    rc = self.probe_ticker_verify(s)
                detail = s["name"]
            else:
                rc = 4
            self.log(i, kind, detail, t0, time.time() - t0, rc)
            self.pc += 1
            if getattr(self, "fork_remaining", None) is not None:
                self.fork_remaining -= 1
                if self.fork_remaining <= 0:
                    print("CHILD_DONE", file=sys.stderr)
                    return 0
        return 0


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("steps")
    ap.add_argument("--workspace", default="/testbed")
    ap.add_argument("--run-dir", required=True)
    ap.add_argument("--think-cap", type=float, default=0.0,
                    help="cap think sleeps (0 = replay without LLM latency)")
    ap.add_argument("--transport", choices=["file", "serial"], default="file",
                    help="file = atverb/go mailbox in run-dir; serial = "
                         "ATVERB/GO lines over the console (in-guest)")
    ap.add_argument("--gui-mode", choices=["auto", "exec", "skip"],
                    default="auto",
                    help="osworld-gen gui steps: exec = run pyautogui code "
                         "in-guest; skip = log only; auto = exec iff a "
                         "display + pyautogui are reachable")
    ap.add_argument("--gui-verify-dir",
                    help="dir of recorded step screenshots (raw/<task>/) for "
                         "advisory GUI-VERIFY divergence lines (needs PIL)")
    ap.add_argument("--gui-timeout", type=int, default=60)
    args = ap.parse_args()

    steps = [json.loads(l) for l in Path(args.steps).read_text().splitlines()
             if l.strip()]
    run_dir = Path(args.run_dir)
    run_dir.mkdir(parents=True, exist_ok=True)

    env = dict(os.environ)
    conda_env = os.environ.get("AGENTSTATE_CONDA_ENV") or "/opt/miniconda3/envs/testbed/bin"
    env["PATH"] = conda_env + ":" + env.get("PATH", "")
    # replay is network-off: pip/apt resolve from the mounted mirror only
    mirror = os.environ.get("AGENTSTATE_MIRROR", "/mirror")
    env["PIP_NO_INDEX"] = "1"
    env["PIP_FIND_LINKS"] = f"{mirror}/wheels/py3 {mirror}/wheels/py36"
    env["HF_DATASETS_OFFLINE"] = "1"
    env["HF_DATASETS_CACHE"] = f"{mirror}/hf/datasets"

    # Local httpbin staged offline on every arm (2026-08-25, SWE-bench
    # re-test; supersedes the 2026-08-24 pytest-httpbin-only staging, whose
    # in-process fixture this requests vintage never uses). requests-1921's
    # suite builds URLs from the HTTPBIN_URL env var (module-level helper),
    # defaulting to httpbin.org. With egress off, the four suite steps that
    # don't set it cost ~8s/test (118 tests ~= 16 min each, measured live
    # 2026-08-25) and a linear cell blows the 3600s budget. Serving httpbin
    # locally from the mirror and exporting HTTPBIN_URL keeps replay fully
    # network-off (owner rule) and deterministic. Steps that set
    # HTTPBIN_URL=...:8765 explicitly hit the same server; the trajectory's
    # own late `python -m httpbin.core --port 8765` then fails to bind, but
    # that step's rc comes from its trailing curl, which we answer — rc is
    # unchanged. The server is a driver child started before every
    # checkpoint, so memory snapshots carry it into restores and forks.
    # check=False: a mirror miss degrades to the trajectory's own mechanics.
    pip = str(Path(conda_env) / "pip")
    try:
        inst = subprocess.run(
            [pip, "install", "--no-cache-dir", "-q", "pytest-httpbin", "httpbin"],
            env=env, check=False, capture_output=True, text=True)
    except OSError as e:
        # non-SWE-bench guests (e.g. OSWorld desktop) have no such pip;
        # staging is a no-op there
        inst = None
        print(f"pytest-httpbin staging skipped: {e}", flush=True)
    if inst is not None:
        print(f"pytest-httpbin staging rc={inst.returncode}: "
              f"{(inst.stdout + inst.stderr).strip()[-120:]}", flush=True)

    httpbin_proc = None
    if inst is not None and inst.returncode == 0:
        httpbin_proc = subprocess.Popen(
            [str(Path(conda_env) / "python"), "-m", "httpbin.core",
             "--host", "127.0.0.1", "--port", "8765"],
            stdin=subprocess.DEVNULL,
            stdout=open(run_dir / "httpbin-server.log", "wb"),
            stderr=subprocess.STDOUT)
        # ready when /get answers — also true if a stale server from a
        # crashed null-arm cell still holds the port (self-healing reuse)
        ready = False
        for _ in range(30):
            try:
                with urllib.request.urlopen(
                        "http://127.0.0.1:8765/get", timeout=1) as r:
                    ready = r.status == 200
            except Exception:  # noqa: BLE001 — not up yet
                pass
            if ready:
                break
            if httpbin_proc.poll() is not None and _ > 2:
                break  # ours died (e.g. bind); keep polling handles stale
            time.sleep(0.5)
        if ready:
            env["HTTPBIN_URL"] = "http://127.0.0.1:8765"
            print("local httpbin ready on 127.0.0.1:8765; HTTPBIN_URL exported",
                  flush=True)
        else:
            print("local httpbin NOT ready; suite steps degrade to fast-fail "
                  "egress (cell will run long)", file=sys.stderr, flush=True)
            # p122-diag: the server's own log names why it never served
            # (import crash vs bind vs slow start) — the file rides run_dir,
            # small by construction (startup output only)
            try:
                srvlog = (run_dir / "httpbin-server.log").read_bytes()
                print("httpbin-server.log (%d bytes):\n%s"
                      % (len(srvlog), srvlog[:3000].decode(errors="replace")),
                      file=sys.stderr, flush=True)
            except OSError as e:
                print(f"httpbin-server.log unreadable: {e}",
                      file=sys.stderr, flush=True)
            if httpbin_proc.poll() is None:
                httpbin_proc.kill()
            httpbin_proc = None

    try:
        driver = Driver(steps, args.workspace, run_dir, args.think_cap, env,
                        transport=args.transport, gui_mode=args.gui_mode,
                        gui_verify_dir=args.gui_verify_dir,
                        gui_timeout=args.gui_timeout)
        rc = driver.run()
    finally:
        if httpbin_proc is not None and httpbin_proc.poll() is None:
            httpbin_proc.terminate()
            try:
                httpbin_proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                httpbin_proc.kill()

    with open(run_dir / "steps-log.csv", "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(["idx", "orig", "lineage", "kind", "detail",
                    "started", "dur_s", "rc"])
        w.writerows(driver.log_rows)
    print(f"driver done: {len(steps)} steps, rc={rc}")
    return rc


if __name__ == "__main__":
    sys.exit(main())
