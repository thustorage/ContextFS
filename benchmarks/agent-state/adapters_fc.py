# SPDX-License-Identifier: Apache-2.0
"""agentvfs-FC baseline adapter — our own machinery (Gate 9c/9d flow).

Per cell: nydusd serves an AgentVfs backend over the instance's RAFS pack;
a Firecracker guest boots root-on-layer and runs the replay driver with
the serial transport (ATVERB/GO lines on the console FIFO).

  checkpoint k: PATCH /vm Paused → PUT /snapshot/create → PATCH /vm
                Resumed + GO → memsnap split → the raw snap-k.mem is
                DELETED (opt 3). Every verb-path checkpoint is a Diff
                (track_dirty_pages, fresh mem path each — FC merges
                a Diff into an existing file) + `split --incremental
                --parent-manifest <mem_base>` (opt 1): only dirty extents
                are hashed, holes inherit the parent's chunk hash, the
                emitted manifest is complete. The one-time Full a Diff
                chain needs as its root is taken at PREPARE (uffd mode),
                off the verb path — the agentenv-fc alignment, whose diff
                baseline is sandbox creation — and side-recorded to
                run/prepare-baseline.json; its chunks live in the store,
                so c1's cumulative-du store reading still accounts for
                them. mem_base = the manifest the current VM process
                started from (set by the prepare baseline, updated per
                checkpoint and per rollback claim; fork children restore
                from the fork checkpoint's complete manifest, unchanged
                by opt 1). DEVICE_STATE save still commits the fs at the
                VMM stop — the memory/fs pairing stays structural.
                AGENTVFS_FC_RESTORE=file keeps the legacy chain: no
                prepare baseline, the first checkpoint on a given VM
                process is Full + a parentless split, raw mem kept (a
                Diff mem file cannot be File-loaded).
                Metric fields (FILE mode — the AGENTVFS_FC_LIVE=0
                opt-out on either arm since the p62 flip, §4ar):
                latency_us = the FC snapshot create call; dump_us = the
                split (O(dirty) when incremental); fs_us = the pause;
                snap_type + diff_pages (SEEK_DATA extents of the Diff mem
                file) record the mode.
                AGENTVFS_FC_LIVE — the live split, DEFAULT ON on the fs
                arm since §4af (p46/p47/p49) and on the block arm since
                the p62 armed-bundle flip (§4ar — the gate-certified
                posture: c46 PASS ×2, consumer sweep green; =0 opts out
                to the file path above on either arm). The RAM leg of every verb-path
                checkpoint becomes:
                the adapter (ancestor of both FC and memsnap — the only
                role yama ptrace_scope=1 permits) pidfd_open+pidfd_getfd's
                the paused FC process's guest_mem memfd and runs
                `memsnap split --firecracker --live --memfd-fd ...` with
                the fd passed down, INSIDE the pause (p46 proved 845 ms,
                and the image must be consistent). Requires the vendored
                FC at a6d4e8f7 or later (state-only snapshots, on the
                fork's virtio-fs-device branch — gitlink-pinned):
                snapshot/create runs WITHOUT mem_file_path —
                a state-only create, no memory file written at all. An
                UNPATCHED FC answers that call with an API error and the
                adapter dies loudly (never a file-path fallback). The
                vmstate still comes from FC — it embeds DEVICE_STATE (the
                memory/fs pairing) and cannot be read live. Present pages
                come from a mincore census on the brokered mapping.
                AGENTVFS_FC_TRACK=1 (the machine-config dirty-tracking
                knob) additionally switches the live Diff present set to
                the true-dirty contract: after the state-only create and
                before the split, the adapter GETs /vm/guest-dirty-log on
                the FC API socket (fetch-and-clear KVM bitmaps — loud on
                any error, never a mincore fallback), saves the JSON under
                the cell's run dir and passes --dirty-bitmap to memsnap;
                the verb metric gains dirty_pages (bits set) next to
                present_pages (the mincore census still runs, off the
                metric path, for the A/B comparison). First Diff after
                boot: the bitmap accumulates since the prepare-time
                baseline fetch, a superset of dirt-since-parent.
                MEASURED CAVEAT (2026-08-25, /tmp/dc-pytest-reset-t1):
                KVM's log records only vCPU-written pages — host-side
                writes into guest RAM (nydusd's DAX fills, vring updates)
                bypass the write-protect and are invisible to it, so a
                dirty-restricted split restores a VM whose first
                virtio-fs op deadlocks on a stale page; the same tracking
                config with the mincore split passes. The contract is
                sound only for lineages that never restore, or once a
                host-writer dirty source (e.g. the DAX-window log) is
                unioned in — hence default-off.
                LIVE metric fields: latency_us = the FULL pause window
                (create + live split), live_hash_us = the live split
                alone, dump_us = 0 (no post-verb dump leg), fs_us = the
                pause, present_pages = the mincore census, diff_pages =
                present_pages for Diffs. AGENTVFS_FC_ASYNC_LAND — the
                --defer-land two-phase live split, DEFAULT ON on the fs
                arm (=0/false/off opts out to the byte-identical sync
                path; the block arm never takes it — the p57 async
                harvest owns that arm's two-phase split). A knob-armed
                live Diff forks the split at the capture point: in-pause
                = the capture only (hash + dedup, NO store mutation);
                memsnap prints `captured <mhash>` once the image is
                guest-independent (mappings dropped) and the VM resumes
                on it, then the proc blocks on stdin. post_verb triggers
                the land (a `land` line / EOF — adapter death lands too,
                so a crash strands no pending state): the store-mutation
                half (pack appends, fsyncs, the envelope commit, the
                index merge) runs while the guest runs, acked by `landed
                <mhash>`. The mhash is final at capture, but
                ckpt_manifest/mem_base promote ONLY at LANDED: a failed
                land (torn-tail-safe — the store stays consistent) leaves
                the lineage at the previous manifest and the next Diff
                chains past the lost checkpoint; rollback/fork/next-
                checkpoint boundaries force-land first. Fields (knob-
                armed verbs only): latency_us's pause window sheds the
                land (create + capture only), live_hash_us = the CAPTURE
                wall, mem_watermark captured→landed, mem_land_us,
                mem_land_reason (forced lands), mem_land_error (lost
                land), mem_land_retry (a leftover capture's pre-pause
                retry riding the next verb's record). p56
                AGENTVFS_FC_LIVE_PREFAULT
                (default ON — fail-closed since the p56-val flip,
                =0/false/off restores the legacy proceed-anyway opt-out;
                live Diffs only) adds an in-pause pre-fault
                leg between create and the split — `memsnap
                prefault-plan` (the safe absent set: mincore-absent ∩
                pagemap-swapped, GPA-translated, size-gated) then
                PUT /vm/pre-fault-memory on the patched FC
                (KVM_PRE_FAULT_MEMORY); the split's own mincore walk is
                the re-walk. Closes the p49 stale-inherit hole (absent
                slots inherit stale parent chunk bytes). p56b: the plan
                first reads the global swap counter — swap-in-use ≤
                AGENTVFS_PREFAULT_SWAP_FLOOR_MIB (default 0) proves the
                stale-inherit class empty (a dirty shmem page can only
                leave RAM via swap) and the plan short-circuits to
                {"ranges":[]} with proof=swap-clean on stderr; the record
                then carries prefault_proof="swap-clean" with
                prefault_skipped null (proven-safe abstention). p56c:
                a dirty GLOBAL counter (this host's standing ~4 GiB of
                daemon swap) no longer ends the proof — the plan also
                reads the guest_mem VMAs' smaps Swap: sum (the adapter
                brokers /proc/<fc-pid>/smaps beside the pagemap fd) and
                guest-clean fires the same empty-plan proof as
                prefault_proof="swap-clean-guest" (distinct from the
                global "swap-clean": the daemon's slots are not the
                guest's); guest-dirty keeps the census + size gate. Any
                failure — absent capability, unpatched binary, tripped
                size gate, a dead census — records prefault_skipped and
                the checkpoint FAILS CLOSED before the split (never
                silent: the verb's resume fence returns the guest to
                Resumed and the failed verb row carries the reason — a
                skipped prefault means the child could inherit stale
                parent bytes, which is exactly the hole the leg exists to
                close); prefault_us
                rides inside latency_us, prefault_ranges / prefault_pages
                / prefault_skipped / prefault_proof ride the verb record.
                Any broker failure dies loudly —
                never a silent file-path fallback. The prepare-time
                baseline Full (_baseline_full) stays file-based: it is
                off the verb path, so the tmpfs saving does not matter
                there. CKPT=fs lineages skip RAM entirely and ignore the
                knob.
  rollback k:   POST /api/v2/agentvfs/rollback {root} on the live daemon
                (fs ref moves) → kill the active FC+daemon+serve → spawn
                a fresh daemon on the same store (its RW-open recovery of
                the dead lineage's unfsynced tail is exactly the discard
                we want) + claim a WARM-POOL Firecracker (pre-spawned,
                parked pre-boot; pool size via AGENTVFS_FC_POOL, default
                1; replenished post-rollback off the verb path) → memsnap
                serve --firecracker on the checkpoint's manifest+store →
                PUT /snapshot/load with the uffd mem backend (opt 2: lazy,
                working-set-sized) → GO with resume_step + lin:restoreN.
                NOTE the pool is FC-only by necessity: a daemon pre-opened
                on the live store either recover-truncates the active
                daemon's unfsynced appends (the f785819 hazard) or, via a
                layered parent_store open (flat read-only), breaks the
                commit chain past one restore. AGENTVFS_FC_RESTORE picks
                coherent MODES, not per-step mixes: =uffd (default) is the
                opt 1–4 chain (Diff splits + memserve + pool + mem files
                dropped); =file is the whole legacy chain (Full snapshots
                + full splits + raw mem kept + File restore) — a Diff mem
                file cannot be File-loaded, so the fallback must pick the
                chain at the checkpoint already.
  fork N:       per child — store layered on parent_store, own daemon
                (AGENTVFS_MEMSERVE_SOCK) + FC, snapshot/load Uffd; one
                family memsnap serve by default (per-child serves on opt-out),
                GO with fork:len; the verb blocks to last-child-done.
"""
import json
import os
import platform
import re
import subprocess
import threading
import time
from pathlib import Path

from adapters_git import (cumulative_enabled, cumulative_store_root,
                          du_bytes, wait_done_timeout_s)

import base64
import ctypes

# -- Leg-2 live split (p46): raw pidfd syscalls + mincore, ctypes only ------
# x86_64 numbers (python's os has none of these); the ADAPTER (ancestor of
# both FC and memsnap) is the only role yama ptrace_scope=1 permits to
# pidfd_getfd — see _live_memfd.
SYS_pidfd_open = 434
SYS_pidfd_getfd = 438
_libc = ctypes.CDLL(None, use_errno=True)
_libc.syscall.restype = ctypes.c_long
_libc.mmap.restype = ctypes.c_void_p
_libc.mmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int,
                       ctypes.c_int, ctypes.c_int, ctypes.c_ssize_t]
_libc.mincore.argtypes = [ctypes.c_void_p, ctypes.c_size_t,
                          ctypes.POINTER(ctypes.c_ubyte)]
_libc.munmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
_U8 = ctypes.c_ubyte


def _sys_pidfd_open(pid):
    r = _libc.syscall(ctypes.c_long(SYS_pidfd_open), ctypes.c_long(pid),
                      ctypes.c_long(0))
    if r < 0:
        e = ctypes.get_errno()
        raise OSError(e, os.strerror(e), "pidfd_open")
    return int(r)


def _sys_pidfd_getfd(pidfd, fd):
    ctypes.set_errno(0)
    r = _libc.syscall(ctypes.c_long(SYS_pidfd_getfd), ctypes.c_long(pidfd),
                      ctypes.c_long(fd), ctypes.c_long(0))
    if r < 0:
        e = ctypes.get_errno()
        raise OSError(e, os.strerror(e), "pidfd_getfd")
    return int(r)


def _rb_tsv(ops):
    """The rollback manifest's TSV wire form (the driver's rb: token —
    same shape the p31 spike's emitter produces; RB_APPLY/RB_END brackets
    are the fifo protocol's, not needed inside the token).

    Phase 31+ (rollback pack): the manifest stays the OP LIST (it drives
    the apply order and the delete/mkdir ops the guest applies locally);
    the file/symlink CONTENT (and restore metadata) now rides the daemon's
    synthetic rollback pack (/mnt/agentvfs/.agentvfs-rbpack — one streamed
    read instead of per-op control-plane fetches). The driver reads the
    pack preferentially and falls back to this manifest's per-op content
    path only when the pack is absent. No wire change here."""
    def xcsv(o):
        return ",".join(f"{n}={v}" for n, v in o.get("xattrs", []))
    lines = []
    for o in ops:
        op, p = o["op"], o["path"]
        if op == "delete":
            lines.append(f"RB\tdelete\t{p}")
        elif op == "mkdir":
            lines.append(f"RB\tmkdir\t{p}\t{o['mode']:o}\t{o['uid']}\t{o['gid']}\t{xcsv(o)}")
        elif op == "file":
            lines.append(f"RB\tfile\t{p}\t{xcsv(o)}")
        elif op == "symlink":
            lines.append(f"RB\tsymlink\t{p}\t{o['uid']}\t{o['gid']}\t{xcsv(o)}")
    return "\n".join(lines) + "\n"

FC = os.environ.get(
    "AGENTVFS_FC_BIN",
    # RELEASE is the record binary since the 2026-08-24 SWE-bench re-test
    # config: built from the pinned 9049b69fc (state-only snapshots +
    # KVM_PRE_FAULT_MEMORY). Debug via override.
    "/home/zzh/agentvfs-public/thirdparty/firecracker/build/cargo_target/release/firecracker")
NYDUSD = os.environ.get(
    "AGENTVFS_NYDUSD_BIN",
    # RELEASE is the record binary since 2026-08-13: the v8rel stash/pop
    # divergence that kept debug the default was rooted and fixed (the
    # st_ino eviction + guest-mtime clobber pair — baselines-config.md §4d;
    # gate14 v13final sphinx subset 8/8 PASS on this binary).
    "/home/zzh/agentvfs-public/target/release/nydusd")
MEMSNAP = os.environ.get(
    "AGENTVFS_MEMSNAP_BIN",
    # RELEASE since 2026-08-20 (§4ad): every recorded split/dump_us baseline
    # was a debug build — the Gate-11 S2 "parse/append-bound" verdict was a
    # debug property; release splits the 4 GiB full-resident shape 3-6x
    # faster with byte-identical manifests.
    "/home/zzh/agentvfs-public/target/release/memsnap")
STORE_DUMP = os.environ.get(
    "AGENTVFS_STORE_DUMP_BIN",
    "/home/zzh/agentvfs-public/target/release/store_dump")
FIX = Path(os.environ.get("AGENTVFS_FC_FIXTURE", "/mnt/disk/agentstate/fc-fixture"))


def phase0_enabled():
    """Phase 0 measurement gate: only AGENTVFS_PHASE0_METRICS=1 enables."""
    return os.environ.get("AGENTVFS_PHASE0_METRICS") == "1"


def sh(cmd, check=True, **kw):
    return subprocess.run(cmd, check=check, **kw)


def sh_out(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw).stdout.strip()


# ---- guest-wedge self-report (p99) ----------------------------------------
# The §4ck daxprobe kernel rides every fs-arm cell: ANY "daxprobe[" line
# in guest.log means the guest's DAX free-range list hit zero — the wedge
# precondition (zero occurrences across the 147 clean p98/v30 cells) —
# ratelimited to 1 Hz while it persists. "blocked for more than" is the
# khungtaskd signature (the original v29 wedge's own trace). wait_done
# polls guest.log at 1 Hz for the cell's whole life, so it doubles as the
# cell-wide wedge watchdog: fail fast with the evidence archived instead
# of burning the full wait timeout on a wedged guest.
_WEDGE_DAXPROBE_MIN = 2   # ≥2 ratelimited lines = sustained exhaustion


def _wedge_lines(text, off):
    """Complete-line scan of guest.log text from byte offset off (the file
    is appended unbuffered; a trailing partial line waits for its \n).
    Returns (new_off, daxprobe_lines, hung_task_lines)."""
    end = text.rfind("\n", off)
    if end < 0:
        return off, [], []
    chunk = text[off:end]
    dax = [l for l in chunk.splitlines()
           if "daxprobe[" in l
           and "daxprobe[umount]" not in l
           and "daxprobe[skip]" not in l]
    hung = [l for l in chunk.splitlines() if "blocked for more than" in l]
    return end + 1, dax, hung


def _scan_fork_children(children, label, run_dir, texts=None):
    """p107: fork children ride the wedge self-report too (the §4cm blind
    spot — wait_done sees only the active lineage's shared guest.log; a
    wedged child used to ride the 600 s fork deadline). Scans each live
    child's dir-local guest.log (offset/counter state rides the child
    dict); on the sustained signature marks the child wedged and archives
    run/wedge-evidence-<label>-c<i>.txt. `texts`: optional per-child
    pre-read log text (the awaited child's read is reused). Returns the
    newly wedged children."""
    wedged = []
    for s in children:
        if s.get("done_seen") or s.get("wedged"):
            continue
        text = (texts or {}).get(s["idx"])
        if text is None:
            try:
                text = (s["dir"] / "guest.log").read_text(errors="replace")
            except FileNotFoundError:
                text = ""
        s["_woff"], d, h = _wedge_lines(text, s.get("_woff", 0))
        if d or h:
            s["dax_hits"] = s.get("dax_hits", []) + d
            s["hung_hits"] = s.get("hung_hits", []) + h
        if len(s.get("dax_hits", [])) >= _WEDGE_DAXPROBE_MIN \
                or s.get("hung_hits"):
            s["wedged"] = True
            try:
                (run_dir / "run"
                 / f"wedge-evidence-{label}-c{s['idx']}.txt").write_text(
                    "daxprobe lines:\n" + "\n".join(s["dax_hits"])
                    + "\nhung-task lines:\n" + "\n".join(s["hung_hits"])
                    + "\n\nguest.log tail:\n" + text[-4000:])
            except OSError:
                pass
            wedged.append(s)
    return wedged


class FcAgentvfsAdapter:
    name = "agentvfs-fc"

    def __init__(self, cfg):
        self.cfg = cfg
        self.iid = cfg["instance"]
        self.shape = cfg["shape"]
        self.run_dir = cfg["run_dir"]
        # short path: unix sockets cap at ~108 chars (SUN_LEN); the gate
        # scripts use /tmp for the same reason
        self.sandbox = Path(os.environ.get(
            "AGENTVFS_FC_SANDBOX_BASE", "/mnt/disk/asfc")) / str(os.getpid())
        self.act = self.sandbox       # active FC+daemon dir (pool claim moves it)
        # Phase 17-F1 decision cell: AGENTVFS_FC_STORE_BASE relocates the
        # pack store (default <sandbox>/store) — e.g. a /dev/shm base to
        # take host durability I/O off the fsync serve path. Fork children
        # keep layering on the (relocated) parent store.
        self._store_base = os.environ.get("AGENTVFS_FC_STORE_BASE")
        self.ckpt_root = {}
        self.ckpt_snap = {}
        self.ckpt_manifest = {}
        self.fc_proc = None
        self._fc_state_lock = threading.RLock()
        self.nydusd_proc = None
        self.serve_proc = None
        self.fifo_fd = None
        self.glog_off = 0
        self.pool = []                # warm FC entries (dicts)
        self._pool_seq = 0
        self._serve_seq = 0
        self.pooled_serve = None      # {"manifest","dir","proc"} for the latest checkpoint
        self.active_serve = None      # claimed {"manifest","dir"}; proc is serve_proc
        self.restore_mode = os.environ.get("AGENTVFS_FC_RESTORE", "uffd")
        self.pool_size = (int(os.environ.get("AGENTVFS_FC_POOL", "1"))
                          if self.restore_mode != "file" else 0)
        # opt 1: the manifest of the memory state the CURRENT VM process
        # started from. uffd mode sets it at prepare (the baseline Full,
        # off the verb path); file mode leaves it None after a fresh boot
        # → first checkpoint is Full; Diff checkpoints inherit against
        # it. Updated at every checkpoint and at every rollback claim.
        self.mem_base = None
        # Manifest v4: the parent-chain DEPTH of mem_base (a dense full is 0,
        # each sparse Diff +1). Drives the dense-flatten cadence (default 16),
        # which keeps the resolver's chain walk bounded without a parentless
        # live capture; updated from the landed manifest's real head at every
        # land/restore/fork. A failed land leaves it and mem_base unchanged.
        self.mem_depth = 0
        # Touched-set hints keyed by the exact manifest being served. A hint
        # is reused only for the same snapshot; load_thint checks the pin again.
        self.serve_thint = {}
        # Phase 32: AGENTVFS_FC_CKPT=fs — RAM-free checkpoints for a
        # pure-inplace lineage. The state triple collapses to the CAS root
        # (no RAM snapshot/split per checkpoint); the lineage only ever
        # rolls back in place and never forks, so no RAM image is consumed.
        self.ckpt_fs_only = os.environ.get("AGENTVFS_FC_CKPT") == "fs"
        if self.ckpt_fs_only and not self._rollback_inplace_enabled():
            raise RuntimeError(
                "AGENTVFS_FC_CKPT=fs (RAM-free checkpoints) requires "
                "AGENTVFS_FC_ROLLBACK=inplace — a pure-inplace lineage: a "
                "RAM-free checkpoint can only be an in-place rollback "
                "target, never a VM-restore or fork source")
        # p57 async harvest: the pending (CAPTURED, unlanded) checkpoint
        # label + the last LANDED root. pending_land is None exactly when
        # the daemon has nothing pending (the watermark the status verb
        # surfaces as pending_capture); labels in pending_land are NOT in
        # ckpt_root until landed. landed_root is the pairing EXPECTATION
        # (the pre-flight check's state (a)): re-based at every land and
        # across every rollback/restore — the swap heads the branch ref at
        # the TARGET root, so "tree unchanged since the last land" is
        # false across a rollback by design (the p57-val2 lesson).
        # pending_capture_seq is the pending label's capture seq — the
        # failed-land probe's disambiguator (last_landed_seq match = the
        # daemon completed the land the POST lost; see _land_pending).
        self.pending_land = None
        self.pending_capture_seq = None
        self.landed_root = None
        # --defer-land async land (fs-arm mem side, DISTINCT from the p57
        # block trackers above): the CAPTURED-unlanded live Diff as
        # (label, mhash, proc, capture_depth), set only when _async_land()
        # armed and the split was a live Diff. ckpt_manifest[label]/mem_base promote
        # ONLY at LANDED (post_verb's _land_pending_mem) — a lost land
        # leaves the lineage at the previous manifest and the next Diff
        # chains past it (sound, torn-tail-safe). Adapter death lands the
        # capture too (memsnap lands on stdin EOF), so a crash strands no
        # pending state — the next process simply never sees the manifest
        # promoted.
        self.pending_mem_land = None
        # The checkpoint verb's pause-window bookkeeping: True exactly
        # while a checkpoint verb on THIS adapter holds the guest Paused
        # (set after the Paused PATCH returns, cleared after the Resumed
        # PATCH). at_verb's resume fence reads it: any raise inside the
        # window (the p56 prefault fail-closed gate, a failed split, a
        # malformed verb body) best-effort-resumes the guest so the GO
        # watch_verbs posts can actually proceed; a pre-pause raise (no
        # window open) must never send a stray Resumed. Rollback/fork
        # pauses don't touch the flag — the fence is checkpoint-scoped.
        self.ckpt_paused = False
        # Phase 0 measurement (AGENTVFS_PHASE0_METRICS=1 only): prepare
        # wall plus the event buffer flushed to run_dir/phase0-events.jsonl
        self.prepare_s = None
        self._phase0_lock = threading.Lock()
        self._phase0_buf = []
        self._phase0_stderr_buf = []
        self._phase0_queue_depth = 0

    def _store(self):
        """The cell's pack store dir (17-F1: AGENTVFS_FC_STORE_BASE override)."""
        if cumulative_enabled():
            # cumulative mode: ONE pack store for the whole run — cells open
            # it RW in turn (the rollback-respawn pattern), so chunks dedup
            # across instances (the metric); wins over AGENTVFS_FC_STORE_BASE
            # and is never torn down
            p = cumulative_store_root() / self.name / "store"
            p.mkdir(parents=True, exist_ok=True)
            return p
        if self._store_base:
            p = Path(self._store_base) / str(os.getpid()) / "store"
            p.mkdir(parents=True, exist_ok=True)
            return p
        return Path(self.sandbox) / "store"

    def _branch(self):
        # cumulative mode mounts a per-cell branch: a fresh cell opening the
        # shared store must NOT rebuild the previous cell's working tree
        # (vfs.rs read_ref on mount rebuilds from the branch head) — the CAS
        # chunks still land in the same pack (cross-instance dedup), only
        # the ref is per-cell. Frozen at first use: the rollback respawn
        # rewrites cfg.json and must remount the SAME branch.
        if cumulative_enabled():
            self._cumul_branch = getattr(
                self, "_cumul_branch",
                f"cum-{int(time.time())}-{os.getpid()}")
            return self._cumul_branch
        return "main"

    @staticmethod
    def _track_dirty():
        # default ON on the fs arm since the p64 leg-C LOG_SHMFD union made
        # the dirty-page contract restore-sound there (2026-08-26 owner
        # decision): Diff splits hash the unioned dirty log (vCPU ∪
        # vhost-user-fs backend) — steady-state 11-56k pages instead of the
        # ~1M-page mincore-resident set, live_hash 0.2-0.4 s vs 1.3-1.5 s.
        # AGENTVFS_FC_TRACK=0 opts out to the mincore census. The block arm
        # stays OFF: FC-native virtio-blk read completions escape both logs
        # (the §4at boundary) — a dirty-restricted split is unsound there.
        v = os.environ.get("AGENTVFS_FC_TRACK")
        if v is not None:
            return v not in ("0", "false", "off")
        return not FcAgentvfsAdapter._block()

    @staticmethod
    def _prefault():
        # guest-RAM pre-fault (the §10 fix) — default ON; AGENTVFS_FC_PREFAULT=0
        # passes asprefault=0 to the guest (the hugepage A/B: with 2M backing
        # the first-touch NPF tax drops 512x and the pre-fault only fattens
        # the mincore Diffs)
        v = os.environ.get("AGENTVFS_FC_PREFAULT")
        if v is not None:
            return v not in ("0", "false", "off")
        return True

    @staticmethod
    def _settled_baseline():
        # p83 settled prepare-baseline — DEFAULT ON since the §4bv flip
        # (c1 capture 808→74 ms, −91%); AGENTVFS_FC_SETTLED_BASELINE=0
        # opts out. The baseline Full's trigger moves from ASRUN_BOOT to
        # PREFAULT_DONE: the vendored FC resets the KVM dirty bitmap on
        # the Full snapshot/create, so baselining the pre-faulted RAM
        # folds the pre-fault's dirty pages into the baseline instead of
        # c1's window
        v = os.environ.get("AGENTVFS_FC_SETTLED_BASELINE")
        if v is not None:
            return v not in ("0", "false", "off")
        return True

    @staticmethod
    def _fuse_timeouts():
        # FUSE entry/attr cache seconds (default 1.0 — the v6/v7 record's
        # value). AGENTVFS_FC_FUSE_TIMEOUT=<secs> raises both for the fs-
        # serving A/B (item: the 3.3x pytest-step residual vs agentenv's
        # block-backed in-guest cache).
        v = float(os.environ.get("AGENTVFS_FC_FUSE_TIMEOUT", "1.0"))
        return v, v

    @staticmethod
    def _rafs_prefetch():
        # RAFS fs-level blob prefetch (warms the blobcache off the guest
        # access path — one candidate reducer of the §12d per-op FUSE
        # serving residual; localfs backend makes it a bulk local copy at
        # mount). Default OFF pending the A/B; AGENTVFS_FC_PREFETCH=1.
        if os.environ.get("AGENTVFS_FC_PREFETCH") != "1":
            return {}
        return {"prefetch": {"enable": True, "prefetch_all": True,
                             "threads": 8, "batch_size": 1048576}}

    @staticmethod
    def _fc_family_serve():
        # p119 family serve: ONE memsnap serve for a fork's whole child
        # family instead of one per child — repeated --sock/
        # --backend-sock pairs (pair order = child order), one manifest,
        # one shared chunk source; per-child served_bytes then comes from
        # the SERVED_CHILD rollup lines. DEFAULT ON since 2026-10-17
        # (evidence: gate9d 43/43 ×2 on the single-pair path + the
        # pytest-5631 fanout A/B 2+2 interleaved: engagement proven via
        # SERVED_CHILD×4 on both forks, fork f1 4.17/4.22 → 3.83/3.83 s,
        # fork f2 suffix-bound parity, rc validation clean);
        # AGENTVFS_FC_FAMILY_SERVE=0 opts back out to per-child serves.
        return os.environ.get("AGENTVFS_FC_FAMILY_SERVE") != "0"

    @staticmethod
    def _fc_serve_hints():
        # Reuse a prior serve's touched set only after its A/B. Default OFF.
        return os.environ.get("AGENTVFS_FC_SERVE_HINTS") == "1"

    @staticmethod
    def _fc_serve_prefault():
        # Fill hinted pages into each child instead of only warming the store.
        return os.environ.get("AGENTVFS_FC_SERVE_PREFAULT") == "1"

    @staticmethod
    def _fc_sibling_echo():
        # Best-effort cross-child fault echo; independent of hint prefetch.
        return os.environ.get("AGENTVFS_FC_SIBLING_ECHO") == "1"

    def _serve_hint_flags(self, manifest):
        if not self._fc_serve_hints():
            return []
        hints = self.serve_thint.get(manifest)
        if not hints:
            return []
        flags = ["--hints", hints]
        if self._fc_serve_prefault():
            flags.append("--prefault")
        return flags

    def _record_serve_thint(self, manifest, text):
        found = list(re.finditer(r"^TOUCHED ([0-9a-f]{64})$", text, re.M))
        if found:
            self.serve_thint[manifest] = found[-1].group(1)

    @staticmethod
    def _hugepages():
        # opt-in for now (the memserve granule path's gate evidence comes
        # first); AGENTVFS_FC_HUGEPAGES=1
        v = os.environ.get("AGENTVFS_FC_HUGEPAGES")
        return v is not None and v not in ("0", "false", "off")

    @staticmethod
    def _dax():
        # virtio-fs DAX window (Phase 13): guest reads/mmaps of RAFS-base
        # files map host blobcache pages straight into the guest — zero
        # FUSE/vhost-user round trips per access. Per-inode marking
        # (dax=inode mount): only base regular files ride DAX; overlay files
        # stay on the FUSE path. Default ON since the §4cl re-flip
        # (2026-09-01, owner call): the §4cj revert's wedge stayed unrooted
        # but never recurred across 147 post-revert DAX-on cells (99 repro +
        # 48 v30 matrix), and the fs-arm kernel default is now
        # vmlinuz-daxprobe — any recurrence self-reports the reclaim state
        # (§4ck). AGENTVFS_FC_DAX=0 opts out (0/1 both honored on both arms;
        # the daemon rejects block+DAX). Window size MiB: AGENTVFS_FC_DAX_WINDOW
        # (default 4096 since the p124 flip 2026-10-20; _dax_window_mib carries
        # the flip chain).
        v = os.environ.get("AGENTVFS_FC_DAX")
        return v is None or v not in ("0", "false", "off")

    @staticmethod
    def _dax_window_mib():
        # p121 flip (2026-10-18): 512 → 2048. The census named the DAX
        # map/unmap pair the post-p120 top class (16–28% of ops, 42–66% of
        # serve); the ladder pinned the class capacity-bound (reclaim churn
        # at 256 ranges), and the window costs no RAM (VA + shared-cache
        # page cache, §13). Evidence: p121 spikes (sm 9031→2036, ops
        # −23.7%, wall −7.4% on the pylint storm cell) + reset-shape
        # restore envelope +3.5% (the fuller-window remap tax, under the
        # +20% bar) + the gate14 fs-arm column at 2048 (48/48, frozen
        # budgets).
        # p124 flip (2026-10-20): 2048 → 4096. p124 measured the question
        # p121 left open (the 4096 restore tail): pylint reset 2+2
        # interleaved, pre-registered bars all passed — rollback 78.9 vs
        # 87.05 ms (−9.4%, tail NEGATIVE: fewer live re-map/remove cycles
        # per reset), checkpoint −24.5%, wall flat, ops −5%, the dax.remap
        # churn gauge 1993 → 2 (60.4% → 0.2% of setupmappings; sphinx
        # cross-check rm −76%, churn 82.4% → 49.3% of a smaller set — the
        # sphinx marked set still exceeds 4096 ranges, the recorded floor).
        # Certification: the gate14 fs-arm column at 4096 on the full
        # p123+p124 stack, 48/48 PASS against the frozen budgets
        # (/mnt/disk/tmp/p14-gate-p124-daxw4096-v3; v2's phase-0 gate9d hit
        # the recorded d5 hot-host flake class — regression satisfied
        # out-of-band by the same build's standalone 43/43, v3 ran with
        # GATE14_SKIP_REGRESSION=1 per the v33 precedent).
        return int(os.environ.get("AGENTVFS_FC_DAX_WINDOW", "4096"))

    @staticmethod
    def _dax_cache_dir(default):
        # p105 shared DAX cache (AGENTVFS_FC_DAX_SHARED_CACHE): the
        # blobcache filecache work_dir SHARED across daemons. The blob
        # files are digest-named, opened create(true)+truncate(false),
        # and pwritten with digest-identical content (the vendor
        # filecache, verified p105), so concurrent daemons on one dir
        # publish the same bytes once; FC mmaps the SAME file into every
        # guest's DAX window -> ONE host page-cache copy for N guests
        # (the p103 finding: per-sandbox work_dirs give N private
        # copies). DEFAULT ON since the §4cr flip (2026-09-02, owner
        # call): v32 full matrix 112/112 with it armed, RAM −31% at N=8
        # on the p105 ladder. =<path> relocates the shared dir;
        # =0/false/off opts out to the per-sandbox cache. GC is manual.
        v = os.environ.get("AGENTVFS_FC_DAX_SHARED_CACHE")
        if FcAgentvfsAdapter._block():
            return default
        if v is not None and v in ("0", "false", "off"):
            return default
        p = Path(v) if v and v not in ("1", "true", "on") \
            else Path("/mnt/disk/agentstate/dax-cache-shared")
        p.mkdir(parents=True, exist_ok=True)
        return p

    @staticmethod
    def _block():
        # Phase 25 block-hybrid serving arm (spec:
        # docs/superpowers/specs/2026-08-17-agentvfs-phase24-block-hybrid-design.md):
        # the guest's root is overlayfs(lower=RO base image on vda, upper=RW
        # ext4 on vdb); the CAS layer is the side-mounted control plane and
        # the checkpoint verb harvests the paused VM's upper into CAS.
        # Images live in <sandbox>/images (content-keyed base-<root>.img +
        # uppers/upper-<root>.img triples); base.ext4/upper.img symlinks are
        # the adapter-owned live bindings repointed at generation boundaries.
        # Mutually exclusive with DAX (the daemon rejects both). Default
        # OFF; AGENTVFS_FC_BLOCK=1.
        v = os.environ.get("AGENTVFS_FC_BLOCK")
        return v is not None and v not in ("0", "false", "off")

    @staticmethod
    def _block_upper_mb():
        return int(os.environ.get("AGENTVFS_FC_BLOCK_UPPER_MB", "512"))

    @staticmethod
    def _capture_dir():
        # p59c harvest relocation (AGENTVFS_FC_CAPTURE_DIR=/dev/shm): move
        # the block checkpoint's capture copy (.copy-*) and harvest scratch
        # (.harvest-work) onto another filesystem so those legs stop
        # competing with the CAS store + builder staging on the saturated
        # images_dir device. The daemon pid-namespaces a per-run subdir
        # under it (safe to share across fork-child daemons) and copies the
        # state-triple upper leg back on-device (EXDEV fallback). Default
        # /dev/shm/agentvfs-capture since the p62 armed-bundle flip (§4ar);
        # ="" / =0 / =off opt out to the on-device layout, and the daemon's
        # p62 capacity guard falls back on-device (loudly, never failing
        # the mount) when the capture fs can't hold 2x the upper.
        v = os.environ.get("AGENTVFS_FC_CAPTURE_DIR")
        if v is None:
            return "/dev/shm/agentvfs-capture"
        if v.strip().lower() in ("", "0", "false", "off", "none"):
            return None
        return v

    @staticmethod
    def _build_pacer():
        # p60a builder writeback pacing (AGENTVFS_FC_BUILD_PACER=1): the
        # daemon's per-commit async image builder front-loads its dirty
        # pages (sync_file_range per staged file + the finished image,
        # fadvise(DONTNEED) on staging after mke2fs) so its GiB-scale
        # materialize never stands deep in Dirty — the rollback/
        # checkpoint verbs' fsync-class calls stop stalling behind the
        # writeback queue. Default OFF (unset) = today's unpaced builder.
        v = os.environ.get("AGENTVFS_FC_BUILD_PACER")
        return v is not None and v not in ("0", "false", "off")

    @staticmethod
    def _build_debounce_ms():
        # p60b build debounce (AGENTVFS_FC_BUILD_DEBOUNCE_MS=<ms>): the
        # daemon's async image builder holds each speculative kick for a
        # quiesce window — a kick landing during the hold replaces the
        # pending root and resets the quiet clock, so a checkpoint/
        # rollback verb burst produces ONE build of the last root, ~the
        # window after the burst goes quiet (fewer, later storms; the
        # builder INFO line gains held_ms/skipped for the validator).
        # The synchronous ensure-image path never debounces; the priced
        # side effect is fork-readiness lag up to the window. Default 0
        # (unset) = today's immediate-kick builder.
        v = os.environ.get("AGENTVFS_FC_BUILD_DEBOUNCE_MS")
        return int(v) if v else 0

    @staticmethod
    def _lazy_build():
        # p61 lazy build (AGENTVFS_FC_LAZY_BUILD): suppress the daemon's
        # per-commit async image-builder kicks entirely — the speculative
        # builds are the gate's writeback storm (pacing and debounce both
        # MEASURED OUT, §4an/§4ao), and only a fork/restore naming the root
        # ever consumes their output. The images_dir stays quiet (the
        # validator reads laziness as the ABSENCE of `built` lines in
        # nydusd.log); the fork path pays the synchronous ensure_image
        # build (6.3–10.1 s measured) explicitly. Moot combination with
        # AGENTVFS_FC_BUILD_DEBOUNCE_MS: no kicks, nothing to hold. Default
        # ON since the p62 armed-bundle flip (§4ar — the gate-certified
        # posture); =0 opts back into the eager per-commit builder.
        v = os.environ.get("AGENTVFS_FC_LAZY_BUILD")
        return v is None or v not in ("0", "false", "off")

    @staticmethod
    def _request_queues():
        # virtio-fs multi-queue serving (Phase 15): N request queues + N
        # daemon worker threads (hiprio folded into worker 0). Default 1 —
        # the single-worker shape. AGENTVFS_FC_REQUEST_QUEUES=N. With the
        # matrix's 2 vCPUs the guest's per-CPU queue pick uses min(2, N)
        # queues.
        return int(os.environ.get("AGENTVFS_FC_REQUEST_QUEUES", "1"))

    @staticmethod
    def _census():
        # Phase 16 attribution census: arms the daemon/memsnap census
        # (AGENTVFS_CENSUS_DIR env, <sandbox>/census dir — census-<role>-
        # <pid>.jsonl streams) and the guest driver's step markers
        # (ascensus=1 kernel cmdline; guest-init.sh exports
        # AGENTVFS_CENSUS=1 for replay_driver). Record-only; no behavior
        # change when off. Default OFF; AGENTVFS_FC_CENSUS=1.
        v = os.environ.get("AGENTVFS_FC_CENSUS")
        return v is not None and v not in ("0", "false", "off")

    @staticmethod
    def _proc_pss_bytes(proc):
        if proc is None:
            return None
        try:
            with open(f"/proc/{proc.pid}/smaps_rollup") as f:
                for line in f:
                    if line.startswith("Pss:"):
                        return int(line.split()[1]) * 1024
        except (OSError, ValueError):
            return None
        return None

    @staticmethod
    def _phase0_us(t0, t1):
        if t0 is None or t1 is None:
            return None
        return int((t1 - t0) * 1e6)

    def _p0_labels(self):
        restore = self.restore_mode
        if restore == "file":
            rollback_mode = "restore_file"
        elif self._rollback_inplace_enabled():
            rollback_mode = "inplace_block" if self._block() else "inplace_fs"
        else:
            rollback_mode = "restore_uffd"
        if self.ckpt_fs_only:
            ckpt_mode = "fs_only"
        elif self._live() and restore != "file":
            ckpt_mode = "live_defer" if self._async_land() else "live_sync"
        else:
            ckpt_mode = "file"
        return {
            "restore_mode": restore,
            "rollback_mode": rollback_mode,
            "ckpt_mode": ckpt_mode,
            "block": self._block(),
            "dax": self._dax(),
            "live": self._live(),
            "track_dirty": self._track_dirty(),
            "live_prefault": self._live_prefault(),
            "async_land": self._async_land(),
            "sparse": self._sparse_enabled(),
            "pool_size": self.pool_size,
        }

    def _phase0_event(self, phase, event, label, ts=None, **fields):
        if not phase0_enabled():
            return
        rec = {"ts": time.monotonic() if ts is None else ts,
               "phase": phase, "event": event, "label": label}
        rec.update(fields)
        with self._phase0_lock:
            self._phase0_buf.append(rec)

    def _phase0_begin(self, phase, stage, label, **fields):
        if not phase0_enabled():
            return None
        t0 = time.monotonic()
        if stage == phase:
            labels = self._p0_labels()
            fields.setdefault("labels", labels)
            if phase == "checkpoint":
                fields.setdefault("mode", labels["ckpt_mode"])
            elif phase == "rollback":
                fields.setdefault("mode", labels["rollback_mode"])
        self._phase0_event(phase, f"{stage}_start", label, ts=t0, **fields)
        return t0

    def _phase0_end(self, phase, stage, label, t0, **fields):
        if t0 is None:
            return None
        t1 = time.monotonic()
        fields["duration_us"] = self._phase0_us(t0, t1)
        if stage == phase:
            labels = self._p0_labels()
            fields.setdefault("labels", labels)
            if phase == "checkpoint":
                fields.setdefault("mode", labels["ckpt_mode"])
            elif phase == "rollback":
                fields.setdefault("mode", labels["rollback_mode"])
        self._phase0_event(phase, f"{stage}_end", label, ts=t1, **fields)
        return t1

    def _phase0_flush(self):
        if not phase0_enabled():
            return
        with self._phase0_lock:
            recs = self._phase0_buf
            stderrs = self._phase0_stderr_buf
            self._phase0_buf = []
            self._phase0_stderr_buf = []
        if not recs and not stderrs:
            return
        try:
            path = Path(self.run_dir) / "phase0-events.jsonl"
            path.parent.mkdir(parents=True, exist_ok=True)
            with open(path, "a") as fh:
                for rec in recs:
                    fh.write(json.dumps(rec, separators=(",", ":")) + "\n")
        except OSError:
            pass
        for name, text in stderrs:
            try:
                path = Path(self.run_dir) / "run" / f"{name}.stderr.log"
                path.parent.mkdir(parents=True, exist_ok=True)
                with open(path, "a") as fh:
                    fh.write(text or "")
            except OSError:
                pass

    def _phase0_save_stderr(self, name, text):
        if not phase0_enabled():
            return
        with self._phase0_lock:
            self._phase0_stderr_buf.append((name, text))

    def _phase0_archive_nydusd_stderr(self):
        if not phase0_enabled():
            return
        import shutil
        base = Path(self.sandbox)
        run = Path(self.run_dir) / "run"
        try:
            run.mkdir(parents=True, exist_ok=True)
        except OSError:
            return
        for src in base.rglob("nydusd.stderr.log"):
            rel = src.relative_to(base)
            if len(rel.parts) == 1:
                dst = run / "nydusd.stderr.log"
            else:
                dst = run / ("nydusd-" + "-".join(rel.parts[:-1])
                             + ".stderr.log")
            try:
                shutil.copy2(src, dst)
            except OSError:
                pass

    def _phase0_write_prepare(self):
        if not phase0_enabled():
            return
        try:
            path = Path(self.run_dir) / "prepare.json"
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(json.dumps({"prepare_s": self.prepare_s}) + "\n")
        except OSError:
            pass

    def _phase0_pause_window(self, label, pause_t0, paused_t1,
                             resume_t0, resume_t1, breakdown, ts=None):
        if pause_t0 is None or paused_t1 is None \
                or resume_t0 is None or resume_t1 is None:
            return
        self._phase0_event(
            "checkpoint", "pause_window", label, ts=ts,
            full_pause_window_us=self._phase0_us(pause_t0, resume_t1),
            paused_interval_us=self._phase0_us(paused_t1, resume_t0),
            breakdown=breakdown)

    def _fixture_bootstrap(self):
        return self.fixture / ("boot-dax.rafs" if self._dax() else "boot.rafs")

    def _fixture_blobs(self):
        return self.fixture / ("blobs-dax" if self._dax() else "blobs")

    def _machine_cfg(self):
        cfg = {"vcpu_count": 2, "mem_size_mib": self._mem_size_mib(),
               "track_dirty_pages": self._track_dirty()}
        if self._hugepages():
            # fail loud at prepare, not at the first FC boot: a 4 GiB VM
            # needs 2048 free 2 MiB pages (pool + fork children add more
            # concurrently — fork N=4 peaks at ~5 live VMs)
            free = 0
            with open("/proc/meminfo") as f:
                for line in f:
                    if line.startswith("HugePages_Free:"):
                        free = int(line.split()[1])
                        break
            need = 2048 * (2 + self.pool_size)   # boot VM + restore(s)
            if free < need:
                raise RuntimeError(
                    f"AGENTVFS_FC_HUGEPAGES: {free} free 2M hugepages, "
                    f"need >= {need}; run: sudo sysctl -w "
                    f"vm.nr_hugepages={need * 2}")
            cfg["huge_pages"] = "2M"
        return cfg

    # ---------------------------------------------------------- helpers
    def fc(self, method, path, body):
        r = subprocess.run(
            ["curl", "-sS", "--unix-socket", str(self.act / "fc.sock"),
             "-X", method, "-H", "Content-Type: application/json",
             "--data-raw", json.dumps(body),
             f"http://localhost{path}"],
            capture_output=True, text=True)
        return r.stdout

    def api(self, method, path, body=None):
        cmd = ["curl", "-sS", "--unix-socket", str(self.act / "api.sock"),
               "-X", method]
        if body is not None:
            cmd += ["-H", "Content-Type: application/json",
                    "-d", json.dumps(body)]
        r = subprocess.run(cmd + [f"http://localhost{path}"],
                           capture_output=True, text=True)
        return r.stdout

    def _runtime_prepare(self):
        resp = json.loads(self.api("POST", "/api/v2/agentvfs/runtime/prepare") or "{}")
        if not resp.get("tree"):
            raise RuntimeError(f"runtime prepare failed: {resp}")
        return resp

    def _runtime_compat(self):
        cfg = self._machine_cfg()
        version = subprocess.run([FC, "--version"], capture_output=True, text=True)
        if version.returncode != 0 or not version.stdout.strip():
            raise RuntimeError(f"firecracker --version failed: {version.stderr.strip()}")
        return {
            "vmm": "firecracker",
            "vmm_version": version.stdout.strip(),
            "mem_bytes": cfg["mem_size_mib"] * 1024 * 1024,
            "vcpus": cfg["vcpu_count"],
            "machine": json.dumps(
                {"arch": platform.machine(), "config": cfg},
                sort_keys=True,
                separators=(",", ":"),
            ),
        }

    def _runtime_publish(self, prepared, manifest):
        body = {
            "tree": prepared["tree"],
            "expected_old": prepared.get("expected_old"),
            "manifest": manifest,
            **self._runtime_compat(),
        }
        resp = json.loads(self.api("POST", "/api/v2/agentvfs/runtime/publish", body) or "{}")
        if not resp.get("commit"):
            raise RuntimeError(f"runtime publish failed: {resp}")
        return resp

    def _write_cfg(self, dir, store=None):
        capture_dir = self._capture_dir()
        debounce_ms = self._build_debounce_ms()
        cfg = {
            "version": 2,
            "backend": {"type": "localfs",
                        "localfs": {"dir": str(self._fixture_blobs())}},
            "cache": {"type": "blobcache", "compressed": False,
                      "validate": False,
                      "filecache": {"work_dir": str(self._dax_cache_dir(dir / "cache"))}},
            "rafs": {"mode": "direct", "validate": False,
                     "enable_xattr": True, **self._rafs_prefetch()},
            "agentvfs": {"store": str(store or (self._store())),
                         "branch": self._branch(),
                         "dax": self._dax() and not self._block(),
                         # Mark scope: the read-hot trees (conda env +
                         # system libs). The repo (/testbed) and everything
                         # else stay unmarked → agent edits copy up on the
                         # plain FUSE path; only marked files are immutable
                         # under DAX (v1 write hole). AGENTVFS_FC_DAX_PREFIXES
                         # overrides (JSON list); [] marks everything.
                         "dax_prefixes": json.loads(os.environ.get(
                             "AGENTVFS_FC_DAX_PREFIXES",
                             '["/opt/miniconda3", "/usr"]')),
                         # deny wins: conda's own mutation area (history db)
                         "dax_exclude_prefixes": json.loads(os.environ.get(
                             "AGENTVFS_FC_DAX_EXCLUDES",
                             '["/opt/miniconda3/conda-meta"]')),
                         "entry_timeout_secs": self._fuse_timeouts()[0],
                         "attr_timeout_secs": self._fuse_timeouts()[1],
                         # Phase 25 block mode: one images dir per RUN (the
                         # sandbox), stable across rollback respawns; fork
                         # children get their own (written inline in _fork).
                         # p59c: AGENTVFS_FC_CAPTURE_DIR relocates the
                         # harvest copy + scratch (default
                         # /dev/shm/agentvfs-capture since the p62 flip,
                         # §4ar; =off opts out; the daemon's p62 capacity
                         # guard falls back on-device when the fs can't
                         # hold 2x the upper).
                         # p60a: AGENTVFS_FC_BUILD_PACER paces the
                         # builder's writeback when set (default off).
                         # p60b: AGENTVFS_FC_BUILD_DEBOUNCE_MS holds
                         # speculative build kicks for a quiesce window
                         # when nonzero (default off).
                         # p61: AGENTVFS_FC_LAZY_BUILD suppresses the
                         # speculative build kicks entirely (default ON
                         # since the p62 flip, §4ar; =0 re-arms the eager
                         # builder; debounce is moot under it —
                         # ensure_image builds on demand).
                         **({"block": {"images_dir": str(self.sandbox / "images"),
                                       "upper_mb": self._block_upper_mb(),
                                       **({"capture_dir": capture_dir}
                                          if capture_dir else {}),
                                       **({"build_pacer": True}
                                          if self._build_pacer() else {}),
                                       **({"build_debounce_ms": debounce_ms}
                                          if debounce_ms else {}),
                                       **({"lazy_build": True}
                                          if self._lazy_build() else {})}}
                            if self._block() else {})},
        }
        (dir / "cfg.json").write_text(json.dumps(cfg))

    # ---------------------------------------------------------- block mode (Phase 25)
    def _block_mint_upper(self, path):
        """A fresh upper image: sparse upper_mb ext4 with the overlay's
        /upper + /work skeleton (the production fresh_upper shape, host-side)."""
        with open(path, "wb") as f:
            f.truncate(self._block_upper_mb() << 20)
        sh(["mke2fs", "-q", "-t", "ext4", "-F", str(path)])
        cmds = path.with_suffix(".mk.cmds")
        cmds.write_text("mkdir /upper\nmkdir /work\n")
        sh(["debugfs", "-w", "-f", str(cmds), str(path)])
        cmds.unlink()

    def _block_prepare(self):
        """Block-mode prepare: the base image for root0 (the empty delta
        over the fixture base) and the first upper, both bound through the
        adapter-owned symlinks the drives attach to. Runs between the
        daemon start (the checkpoint + ensure-image verbs need it) and the
        FC boot (the drives must resolve at InstanceStart).

        THE PHYSICAL-STABILITY RULE (the reset-shape panic lesson): the
        guest's page cache holds ext4 blocks of the image it was BORN with;
        binding a same-logical-content/different-layout image under a warm
        cache is corruption. So vda's binding is per-LINEAGE: set once at
        prepare and NEVER repointed mid-run (restores/forks continue the
        RAM lineage, their caches match the birth image). Newer committed
        roots get images built (the async kicks + ensure verb) for the
        fabric story — a cross-host child builds image@root from the
        fetched CAS store — never for an in-run restore."""
        images = self.sandbox / "images"
        (images / "uppers").mkdir(parents=True, exist_ok=True)
        upper0 = images / "uppers" / "upper-fresh-0.img"
        self._block_mint_upper(upper0)
        self._block_live_upper = f"uppers/{upper0.name}"
        os.symlink(self._block_live_upper, images / "upper.img")
        # root0: the harvest of the empty upper is a no-op delta commit.
        resp = json.loads(self.api("POST", "/api/v2/agentvfs/checkpoint") or "{}")
        root0 = resp.get("root")
        if not root0:
            raise RuntimeError(f"block prepare: root0 checkpoint failed: {resp}")
        rep = json.loads(self.api("POST", "/api/v2/agentvfs/block/ensure_image",
                                  {"root": root0, "fresh_upper": False}) or "{}")
        img = rep.get("image")
        if not img or not Path(img).exists():
            raise RuntimeError(f"block prepare: ensure_image failed: {rep}")
        self._block_lineage_image = Path(img).name
        os.symlink(self._block_lineage_image, images / "base.ext4")
        (self.run_dir / "run").mkdir(exist_ok=True)
        (self.run_dir / "run" / "block-prepare.json").write_text(json.dumps({
            "root0": root0, "image": img, "built": rep.get("built"),
            "wall_ms": rep.get("wall_ms")}, indent=1) + "\n")

    def _block_rebind_upper(self, root, restore_paths=()):
        """Generation boundary (rollback): a FRESH sparse copy of the
        checkpoint's upper copy on vdb (the triple's artifact stays
        immutable; the restored VM writes its own copy). vda is NOT
        rebound — the physical-stability rule keeps it at the lineage's
        birth image (see _block_prepare). restore_paths: optional
        [{"root": <hex>, "path": "/abs"}] single-file restores applied to
        the fresh copy while it is still OFFLINE (no VM has it bound) —
        the wired Phase-28 inverse harvest, a file as committed at another
        root without a full rollback."""
        images = self.sandbox / "images"
        triple = images / "uppers" / f"upper-{root}.img"
        seq = getattr(self, "_block_useq", 0) + 1
        self._block_useq = seq
        live = images / "uppers" / f"upper-live-{seq}.img"
        sh(["cp", "--sparse=always", str(triple), str(live)])
        self._block_restore_paths(live, restore_paths)
        upper_link = images / "upper.img"
        if upper_link.exists() or upper_link.is_symlink():
            upper_link.unlink()
        os.symlink(f"uppers/{live.name}", upper_link)
        self._block_live_upper = f"uppers/{live.name}"
        return {"upper": live.name}

    def _block_restore_paths(self, upper_img, restore_paths):
        """POST block/restore_path for each {"root","path"} against the
        ACTIVE daemon (rollback: the freshly claimed one; fork: the
        parent's) writing the OFFLINE upper image `upper_img`. Loud on a
        non-RestoreReport response."""
        reports = []
        for rp in restore_paths:
            rep = json.loads(self.api("POST", "/api/v2/agentvfs/block/restore_path",
                                      {"root": rp["root"], "path": rp["path"],
                                       "upper": str(upper_img)}) or "{}")
            if "path" not in rep or "kind" not in rep:
                raise RuntimeError(
                    f"block restore_path {rp} failed: {rep}")
            reports.append(rep)
        return reports

    def _start_nydusd(self, dir, memserve_bsock=None):
        env = dict(os.environ)
        if memserve_bsock:
            # the vendored daemon's cooperative-registration marked block
            env["AGENTVFS_MEMSERVE_SOCK"] = str(memserve_bsock)
        if os.environ.get("AGENTVFS_DEBUG_CK_RM_HOLD_MS") and not self._block():
            # p98 hazard injection: the ck hook arms this trigger file right
            # before each verb-path pause; the daemon holds the next
            # removemapping reply across the snapshot boundary (a
            # deterministic consumed-not-replied loss).
            env["AGENTVFS_DEBUG_RM_HOLD_FILE"] = str(self.sandbox / "rm-hold-arm")
            env["AGENTVFS_DEBUG_RM_HOLD_MS"] = os.environ["AGENTVFS_DEBUG_CK_RM_HOLD_MS"]
        argv = [NYDUSD, "virtiofs",
                "--sock", str(dir / "vhost.sock"),
                "--rlimit-nofile", "0",
                "--apisock", str(dir / "api.sock"),
                "--log-file", str(dir / "nydusd.log"),
                "--config", str(dir / "cfg.json"),
                "--bootstrap", str(self._fixture_bootstrap())]
        if self._request_queues() != 1:
            argv += ["--request-queues", str(self._request_queues())]
        stderr_arg = subprocess.DEVNULL
        stderr_fh = None
        if phase0_enabled():
            ep = Path(dir) / "nydusd.stderr.log"
            ep.parent.mkdir(parents=True, exist_ok=True)
            stderr_fh = open(ep, "ab", buffering=0)
            stderr_arg = stderr_fh
        try:
            proc = subprocess.Popen(
                argv,
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                stderr=stderr_arg, env=env)
        finally:
            if stderr_fh is not None:
                stderr_fh.close()
        deadline = time.time() + 30
        while time.time() < deadline:
            if proc.poll() is not None:
                raise RuntimeError(
                    f"nydusd exited with rc={proc.returncode} before becoming ready — see {dir}/nydusd.log")
            if (dir / "vhost.sock").exists() and (dir / "api.sock").exists():
                return proc
            time.sleep(0.2)
        raise RuntimeError(f"nydusd sockets never appeared — see {dir}/nydusd.log")

    def _start_fc(self, dir, glog_path=None):
        """FC with cwd=dir (the vmstate's relative vhost.sock resolves
        there). The ACTIVE guest's serial console appends to the shared
        sandbox guest.log (verb_events tracks one offset across restore
        generations); fork children get their own dir-local logs."""
        fifo = dir / "fifo"
        if fifo.exists():
            fifo.unlink()
        os.mkfifo(fifo)
        ffd = os.open(fifo, os.O_RDWR | os.O_NONBLOCK)
        glog = open(glog_path or (self.sandbox / "guest.log"), "ab", buffering=0)
        fclog = open(dir / "fc.log", "ab", buffering=0)
        proc = subprocess.Popen(
            [FC, "--api-sock", "fc.sock", "--id", f"agentstate-{os.getpid()}"],
            cwd=dir, stdin=ffd, stdout=glog, stderr=fclog)
        deadline = time.time() + 30
        while time.time() < deadline:
            if (dir / "fc.sock").exists():
                return proc, ffd
            time.sleep(0.2)
        raise RuntimeError(f"fc.sock never appeared — see {dir}/fc.log")

    def _start_serve(self, manifest, store, dir):
        """memsnap serve --firecracker: binds --sock (FC's uffd backend)
        and --backend-sock (nydusd's SET_MEM_TABLE registration) before
        either peer connects (gate9d start_serve order)."""
        slog = open(dir / "serve.log", "ab", buffering=0)
        argv = [MEMSNAP, "serve", "--firecracker",
                "--manifest", manifest, "--store", str(store),
                "--sock", str(dir / "serve.sock"),
                "--backend-sock", str(dir / "serve-backend.sock")]
        hint_flags = self._serve_hint_flags(manifest)
        argv += hint_flags
        if hint_flags:
            slog.write(f"SERVE_HINTS manifest={manifest} flags={' '.join(hint_flags)}\n".encode())
        proc = subprocess.Popen(
            argv, stdin=subprocess.DEVNULL, stdout=slog, stderr=subprocess.STDOUT)
        deadline = time.time() + 30
        while time.time() < deadline:
            if (dir / "serve.sock").exists() and (dir / "serve-backend.sock").exists():
                return proc
            time.sleep(0.1)
        raise RuntimeError(f"memsnap serve sockets never appeared — see {dir}/serve.log")

    def _start_serve_family(self, manifest, store, cdirs, log_path):
        """p119 family serve: ONE memsnap serve --firecracker for the whole
        fork family — repeated --sock/--backend-sock pairs (pair i belongs
        to child i; each child's nydusd/FC still connect to ITS pair), one
        manifest, one shared chunk source. Binds every pair before
        returning (the same 30 s deadline discipline as _start_serve); the
        single stdout/stderr stream goes to log_path (serve-family.log)."""
        log_path.parent.mkdir(parents=True, exist_ok=True)
        slog = open(log_path, "ab", buffering=0)
        argv = [MEMSNAP, "serve", "--firecracker",
                "--manifest", manifest, "--store", str(store)]
        hint_flags = self._serve_hint_flags(manifest)
        argv += hint_flags
        if hint_flags:
            slog.write(f"SERVE_HINTS manifest={manifest} flags={' '.join(hint_flags)}\n".encode())
        if self._fc_sibling_echo() and len(cdirs) > 1:
            argv.append("--echo")
        for d in cdirs:
            argv += ["--sock", str(d / "serve.sock"),
                     "--backend-sock", str(d / "serve-backend.sock")]
        proc = subprocess.Popen(
            argv, stdin=subprocess.DEVNULL, stdout=slog, stderr=subprocess.STDOUT)
        deadline = time.time() + 30
        while time.time() < deadline:
            if proc.poll() is not None:
                raise RuntimeError(
                    f"memsnap family serve exited early — see {log_path}")
            if all((d / "serve.sock").exists() and (d / "serve-backend.sock").exists()
                   for d in cdirs):
                return proc
            time.sleep(0.1)
        proc.kill()
        raise RuntimeError(f"memsnap family serve sockets never appeared — see {log_path}")

    def _kill_active(self):
        with self._fc_state_lock:
            for p in (self.fc_proc, self.nydusd_proc):
                if p and p.poll() is None:
                    p.kill()
                    p.wait(timeout=10)
            if self.serve_proc:
                if self._fc_serve_hints():
                    try:
                        rc = self.serve_proc.wait(timeout=2)
                    except subprocess.TimeoutExpired:
                        self.serve_proc.kill()
                        rc = None
                    if rc == 0 and self.active_serve:
                        try:
                            text = (self.active_serve["dir"] / "serve.log").read_text(
                                errors="replace")
                            self._record_serve_thint(self.active_serve["manifest"], text)
                        except OSError:
                            pass
                elif self.serve_proc.poll() is None:
                    self.serve_proc.kill()
                self.serve_proc.wait(timeout=10)
            self.active_serve = None
            self.fc_proc = self.nydusd_proc = self.serve_proc = None
            for f in ("vhost.sock", "api.sock", "fc.sock",
                      "serve.sock", "serve-backend.sock"):
                try:
                    (self.act / f).unlink()
                except FileNotFoundError:
                    pass

    # ---------------------------------------------------------- warm pool
    # FC-only by design (see module docstring): a pre-spawned daemon on the
    # live store is a recover-truncate hazard, and a layered (parent_store)
    # pool daemon breaks the commit chain past one restore.
    def _pool_spawn(self):
        """One pre-boot Firecracker parked at its own pool dir. No fs
        state, so it can be spawned at any time."""
        self._pool_seq += 1
        pdir = self.sandbox / f"pool-{self._pool_seq}"
        pdir.mkdir(parents=True)
        fc, ffd = self._start_fc(pdir)
        self.pool.append({"dir": pdir, "fc": fc, "fifo_fd": ffd})

    def _pool_claim(self):
        if not self.pool:
            self._pool_spawn()  # cold claim — still correct, just slower
        return self.pool.pop()

    def _pool_spawn_serve(self, manifest):
        """Pre-arm a memsnap serve for the checkpoint just taken (post-
        checkpoint post_verb). The serve's store open is read-only and its
        manifest covers exactly the pages the next rollback may restore —
        spawning it here takes its O(store-index) startup (measured
        0.3–0.6 s) off the rollback path. A rollback to a non-latest
        checkpoint would miss and start a fresh serve at claim."""
        if self.pooled_serve and self.pooled_serve["proc"].poll() is None:
            self.pooled_serve["proc"].kill()   # unclaimed previous serve
        self.pooled_serve = None
        self._serve_seq += 1
        sdir = self.sandbox / f"servepool-{self._serve_seq}"
        sdir.mkdir(parents=True)
        proc = self._start_serve(manifest, self._store(), sdir)
        self.pooled_serve = {"manifest": manifest, "dir": sdir, "proc": proc}

    def _serve_claim(self, manifest):
        """The pooled serve only ever covers the LATEST checkpoint (the
        reset shape's rollback target); anything else starts fresh.
        Returns (dir, proc, pooled_hit)."""
        ps = self.pooled_serve
        self.pooled_serve = None
        if ps and ps["manifest"] == manifest and ps["proc"].poll() is None:
            self.active_serve = {"manifest": manifest, "dir": ps["dir"]}
            return ps["dir"], ps["proc"], True
        if ps and ps["proc"].poll() is None:
            ps["proc"].kill()
        proc = self._start_serve(manifest, self._store(), self.act)
        self.active_serve = {"manifest": manifest, "dir": self.act}
        return self.act, proc, False

    def _glog_tail(self, marker, timeout=600):
        deadline = time.time() + timeout
        while time.time() < deadline:
            try:
                text = (self.sandbox / "guest.log").read_text(errors="replace")
            except FileNotFoundError:
                text = ""
            if marker in text:
                return text
            time.sleep(0.2)
        raise TimeoutError(f"guest marker {marker!r} never appeared")

    # ---------------------------------------------------------- harness API
    def _fixture_dir(self):
        """Per-instance fixture dir; the OSWorld arm overrides this with the
        single shared desktop pack (fc_fixture_osworld.sh)."""
        return FIX / self.iid

    def _extra_boot_args(self):
        """Arm-specific extra kernel cmdline (OSWorld: astask=<id>)."""
        return ""

    def _mem_size_mib(self):
        return 4096

    def _build_fixture(self, dax):
        """Build the per-instance fixture when missing; the OSWorld arm
        overrides with fc_fixture_osworld.sh (shared prebuilt pack)."""
        argv = ["bash", str(Path(__file__).parent / "fc_fixture.sh"), self.iid]
        if dax:
            argv.append("--dax")
        sh(argv)

    def prepare(self):
        t_prepare = time.perf_counter()
        p0_prepare = self._phase0_begin("prepare", "prepare", "prepare")
        err = None
        try:
            self._prepare_stages()
        except BaseException as exc:  # noqa: BLE001 — re-raised unchanged
            err = exc
            try:
                self._phase0_event(
                    "prepare", "prepare_error", "prepare",
                    error=f"{type(exc).__name__}: {exc}")
            except BaseException:  # noqa: BLE001 — never mask original
                pass
            raise
        finally:
            try:
                self.prepare_s = time.perf_counter() - t_prepare
                if err is None:
                    self._phase0_end("prepare", "prepare", "prepare",
                                     p0_prepare, prepare_s=self.prepare_s)
                else:
                    self._phase0_end(
                        "prepare", "prepare", "prepare", p0_prepare,
                        prepare_s=self.prepare_s, status="failed",
                        error=f"{type(err).__name__}: {err}")
                self._phase0_write_prepare()
            except BaseException:  # noqa: BLE001 — never mask original
                pass
            try:
                self._phase0_flush()
            except BaseException:  # noqa: BLE001 — never mask original
                pass

    def _prepare_stages(self):
        p0 = self._phase0_begin("prepare", "fixture_check", "prepare")
        self.fixture = self._fixture_dir()
        boot = self.fixture / "boot.rafs"
        if not boot.exists() or boot.stat().st_size == 0:
            self._build_fixture(dax=False)
        bootstrap = self._fixture_bootstrap()
        if self._dax() and (not bootstrap.exists() or bootstrap.stat().st_size == 0):
            # DAX pack variant (uncompressed blob); the record fixture stays
            # untouched — separate boot-dax.rafs / blobs-dax / irfs-dax files
            self._build_fixture(dax=True)
        self._phase0_end("prepare", "fixture_check", "prepare", p0)
        p0 = self._phase0_begin("prepare", "uffd_check", "prepare")
        if self.restore_mode != "file" and \
                not os.access("/dev/userfaultfd", os.R_OK | os.W_OK):
            raise RuntimeError("/dev/userfaultfd not accessible; "
                               "run: sudo chmod 0666 /dev/userfaultfd")
        self._phase0_end("prepare", "uffd_check", "prepare", p0)
        p0 = self._phase0_begin("prepare", "sandbox_setup", "prepare")
        self.sandbox.mkdir(parents=True, exist_ok=True)
        if self._census():
            # Phase 16 census output dir: one global set covers both
            # spawn paths — _start_nydusd copies dict(os.environ) and
            # _start_serve inherits it (every later daemon/serve spawn —
            # rollback respawn, fork children — sees the same value).
            cdir = self.sandbox / "census"
            cdir.mkdir(exist_ok=True)
            os.environ["AGENTVFS_CENSUS_DIR"] = str(cdir)
        if self.restore_mode == "file" and self._hugepages():
            raise RuntimeError("AGENTVFS_FC_HUGEPAGES needs uffd mode: FC cannot "
                               "File-load a hugetlbfs-backed snapshot")
        self._phase0_end("prepare", "sandbox_setup", "prepare", p0)
        p0 = self._phase0_begin("prepare", "cfg_write", "prepare")
        self._write_cfg(self.sandbox)
        self._phase0_end("prepare", "cfg_write", "prepare", p0)
        p0 = self._phase0_begin("prepare", "nydusd", "prepare")
        self.nydusd_proc = self._start_nydusd(self.sandbox)
        self._phase0_end("prepare", "nydusd", "prepare", p0)
        if self._block():
            p0 = self._phase0_begin("prepare", "block_prepare", "prepare")
            self._block_prepare()
            self._phase0_end("prepare", "block_prepare", "prepare", p0)
        p0 = self._phase0_begin("prepare", "fc", "prepare")
        self.fc_proc, self.fifo_fd = self._start_fc(self.sandbox)
        self._phase0_end("prepare", "fc", "prepare", p0)
        p0 = self._phase0_begin("prepare", "fc_config", "prepare")
        self.fc("PUT", "/machine-config",
                # track_dirty_pages ON by default on the fs arm (p64 leg C,
                # 2026-08-26 owner decision; AGENTVFS_FC_TRACK=0 opts out):
                # the dirty-page contract is restore-sound since the
                # LOG_SHMFD union — Diff splits hash the unioned dirty log
                # (GET /vm/guest-dirty-log, fetch-and-clear: vCPU ∪
                # vhost-user-fs backend) instead of the ~1M-page
                # mincore-resident set. The write-protect cost on AMD
                # (no PML — every first write per page per epoch is an NPF
                # exit; the §10 record measured 1.59M NPFs per cell at the
                # whole-cell/boot posture) measured NOT significant in the
                # p64 workload cells (exec Σ flat within noise). The block
                # arm never lands here (the fence in _track_dirty) — its
                # virtio-blk completions escape both logs (§4at boundary).
                # huge_pages "2M" (AGENTVFS_FC_HUGEPAGES=1): hugetlbfs
                # guest RAM — 2 MiB NPT entries kill the demand-map NPF
                # storm at its root (bare-probe qemu parity, §10). The
                # vmstate carries the flag, so restores/fork children
                # inherit it; the memsnap serve fills whole 2 MiB granules
                # through uffd (memserve_fc granule path). Diff snapshots
                # ride FC's mincore fallback (hugetlbfs-aware: a resident
                # hugepage reports as 512 4K markers — fatter Diffs,
                # correct). Needs reserved hugepages on the host
                # (sudo sysctl -w vm.nr_hugepages=<N>; 4 GiB = 2048 per
                # live VM — boot + pool + fork children overlap).
                self._machine_cfg())
        self.fc("PUT", "/boot-source", {
            # kernel override (AGENTVFS_FC_KERNEL): guest-kernel A/Bs —
            # the stock fixture kernel is Ubuntu 6.17.0-35-generic. BLOCK
            # runs default to vmlinuz-dax (2026-08-17, the REDIRECT_DIR
            # owner call): CONFIG_OVERLAY_FS_REDIRECT_DIR=y there lets the
            # guest rename LOWER dirs (stock answers EXDEV), and the block
            # initrd's overlay.ko is vermagic-paired to it (a stock-kernel
            # block boot fails loudly at the overlay mount). FS-arm runs —
            # plain AND DAX — default to vmlinuz-rellessprobe
            # (2026-10-25, the p130 flip): the p126 notify/lazy stack plus
            # release-less read-only opens. Evidence: 2+2 A/Bs on two
            # instances, old-kernel fallback, and the gate14 fs-arm column
            # PASS 48/48 on v4 + children-index opt-in + this kernel.
            # notify2lazyprobe / notify2probe / daxprobe / compound / dax
            # remain the fallbacks. AGENTVFS_FC_KERNEL wins.
            "kernel_image_path": os.environ.get(
                "AGENTVFS_FC_KERNEL",
                str(FIX / "vmlinuz-dax")
                if self._block() and (FIX / "vmlinuz-dax").exists()
                else str(FIX / "vmlinuz-rellessprobe")
                if (FIX / "vmlinuz-rellessprobe").exists()
                else str(FIX / "vmlinuz-notify2lazyprobe")
                if (FIX / "vmlinuz-notify2lazyprobe").exists()
                else str(FIX / "vmlinuz-notify2probe")
                if (FIX / "vmlinuz-notify2probe").exists()
                else str(FIX / "vmlinuz-daxprobe")
                if (FIX / "vmlinuz-daxprobe").exists()
                else str(FIX / "vmlinuz-compound")
                if (FIX / "vmlinuz-compound").exists()
                else str(FIX / "vmlinuz-dax")
                if self._dax() and (FIX / "vmlinuz-dax").exists()
                else str(FIX / "vmlinuz")),
            "initrd_path": os.environ.get(
                "AGENTVFS_FC_INITRD",
                str(FIX / ("irfs-block-overlay.cpio.gz" if self._block()
                           else "irfs-dax.cpio.gz" if self._dax() else "irfs.cpio.gz"))),
            "boot_args": f"console=ttyS0 reboot=k panic=1 pci=off asshape={self.shape}"
                         + self._extra_boot_args()
                         + ("" if self._prefault() else " asprefault=0")
                         # Phase 16 census: guest-init.sh greps the cmdline
                         # and exports AGENTVFS_CENSUS=1 → the driver emits
                         # begin/end step markers around exec steps
                         + (" ascensus=1" if self._census() else "")
                         # Phase 19-S1 spike: probe-init marker for the
                         # block-image hash oracle initrd (env-gated)
                         + (" asprobe=1" if os.environ.get("AGENTVFS_FC_PROBE") else "")
                         # Phase 25/26 block arm: sync-point checkpoints —
                         # Phase 34 upgrades the point to a FREEZE (the
                         # driver FIFREEZEs the upper sb before posting:
                         # a sync never checkpoints jbd2, so the harvest's
                         # home-block reads could be seconds stale)
                         + (" asblocksync=1" if self._block() else "")
                         # Phase 34: asrbapply=0 A/Bs the compiled rollback
                         # apply helper against the driver's python apply
                         # (guest-side RBAPPLY_SPLIT lines on both paths)
                         + (" asrbapply=0" if os.environ.get("AGENTVFS_FC_RBAPPLY") == "0" else "")
                         # Phase 43: asrbdrain=0 A/Bs the guest-side drain
                         # (the block arm's drained rollback — default ON;
                         # AGENTVFS_FC_RBDRAIN=0 is the continuity-control
                         # arm, reproducing the pre-drain residual)
                         + (" asrbdrain=0" if os.environ.get("AGENTVFS_FC_RBDRAIN") == "0" else "")
                         # p122: the fs arm's drained in-place rollback arms
                         # via asfsdrain=1 (the driver quiesces + syncs,
                         # then acks; the host swaps on a stopped guest).
                         # Leg absent = undrained (the pre-p122 posture).
                         + (" asfsdrain=1" if self._fs_drain_enabled() else "")})
        fs_body = {"fs_id": "agentvfs", "socket": "vhost.sock", "tag": "agentvfs"}
        if self._dax():
            # the FC fork's DAX window: a shared-memory BAR carved into the
            # guest GPA space, filled on demand via SHMEM_MAP requests
            fs_body["dax_window_size_mib"] = self._dax_window_mib()
        if self._request_queues() != 1:
            # Phase 15 multi-queue serving: N request queues in the config
            # space; the daemon side rides --request-queues (same value).
            fs_body["num_request_queues"] = self._request_queues()
        self.fc("PUT", "/fs/agentvfs", fs_body)
        if os.environ.get("AGENTVFS_FC_PROBE_DRIVE"):
            # Phase 19-S1 spike: a read-only ext4 image as /dev/vda, served
            # by the vendored fork's File-backend virtio-blk (MMIO). Boot
            # path only — restore/fork plumbing is 19-D. Default off.
            # 19-S2 sets AGENTVFS_FC_PROBE_RW=1: the image becomes the
            # guest's RW workspace root (a RO attach would let busybox
            # mount silently fall back to read-only).
            self.fc("PUT", "/drives/probe", {
                "drive_id": "probe",
                "path_on_host": os.environ["AGENTVFS_FC_PROBE_DRIVE"],
                "is_root_device": False,
                "is_read_only": not os.environ.get("AGENTVFS_FC_PROBE_RW")})
        if self._block():
            # Phase 25: the overlay pair. SYMLINK paths are attached so
            # generation boundaries (restore/fork) rebind content by
            # repointing (S-b's measured contract: snapshot/load must be
            # the restore FC's first config call — drives ride the vmstate).
            # vda is read-only: the RO base is shared across children.
            images = self.sandbox / "images"
            self.fc("PUT", "/drives/vda", {
                "drive_id": "vda",
                "path_on_host": str(images / "base.ext4"),
                "is_root_device": False,
                "is_read_only": True})
            self.fc("PUT", "/drives/vdb", {
                "drive_id": "vdb",
                "path_on_host": str(images / "upper.img"),
                "is_root_device": False,
                "is_read_only": False})
        self.fc("PUT", "/actions", {"action_type": "InstanceStart"})
        self._phase0_end("prepare", "fc_config", "prepare", p0)
        p0 = self._phase0_begin("prepare", "boot_wait", "prepare")
        self._glog_tail("ASRUN_BOOT", timeout=180)
        self._phase0_end("prepare", "boot_wait", "prepare", p0)
        if self.pool_size:
            p0 = self._phase0_begin("prepare", "pool_spawn", "prepare")
            self._pool_spawn()  # first warm FC; FC-only pool has no fs state
            self._phase0_end("prepare", "pool_spawn", "prepare", p0)
        if self.restore_mode != "file":
            p0 = self._phase0_begin("prepare", "settled_wait", "prepare")
            if self._settled_baseline() and self._prefault():
                # p83: baseline the SETTLED RAM — wait for the guest's
                # pre-fault to finish (a few seconds after ASRUN_BOOT;
                # ASRUN_BOOT stays the boot-failure bound above). With
                # asprefault=0 PREFAULT_DONE never prints, so the knob
                # falls back to the ASRUN_BOOT trigger. A pre-fault that
                # FAILS (ASRUN_WARN, no marker) trips the timeout loudly —
                # never baseline on unsettled RAM by accident.
                self._glog_tail("PREFAULT_DONE", timeout=60)
            self._phase0_end("prepare", "settled_wait", "prepare", p0)
            p0 = self._phase0_begin("prepare", "baseline", "prepare")
            self._baseline_full()
            self._phase0_end("prepare", "baseline", "prepare", p0)

    def _baseline_full(self):
        """The one-time Full snapshot every Diff chain needs as its root,
        taken at prepare — off the verb path (the agentenv-fc alignment:
        its diff baseline is sandbox creation). NOTE (Leg 2): this stays
        FILE-BASED even under AGENTVFS_FC_LIVE=1 — it is off the verb
        path, so the live split's pause-window saving does not apply here,
        and keeping it on the stock path means the live knob's blast
        radius is exactly the verb-path RAM leg. After this, EVERY verb-
        path checkpoint of the fresh-booted VM is a Diff; the ~3 s Full
        no longer lands on c1 (the fanout shape's 2-checkpoint median had
        kept it visible — the v6 "checkpoint (fanout)" row). uffd chain
        only: file mode keeps Full-on-verb-path (a Diff mem file cannot
        be File-loaded). Mid-step pause is content-safe: FC dirty
        tracking is a superset of truly-dirty, so c1's Diff carries every
        page written since this baseline. Side-recorded to
        run/prepare-baseline.json (the §5 fork_snapshot_bytes precedent);
        the chunks live in the store, so c1's cumulative-du store reading
        still accounts for them. Rollback never targets the baseline —
        only its manifest anchors the chain (mem_base)."""
        t0 = time.perf_counter()
        p0 = self._phase0_begin("prepare", "baseline_pause_patch", "prepare")
        self.fc("PATCH", "/vm", {"state": "Paused"})
        self._phase0_end("prepare", "baseline_pause_patch", "prepare", p0)
        p0 = self._phase0_begin("prepare", "baseline_snapshot_create", "prepare")
        self.fc("PUT", "/snapshot/create", {
            "snapshot_path": str(self.sandbox / "snap-baseline.vmstate"),
            "mem_file_path": str(self.sandbox / "snap-baseline.mem"),
            "snapshot_type": "Full"})
        self._phase0_end("prepare", "baseline_snapshot_create", "prepare", p0)
        t_snap = (time.perf_counter() - t0) * 1e6
        p0 = self._phase0_begin("prepare", "baseline_resume_patch", "prepare")
        self.fc("PATCH", "/vm", {"state": "Resumed"})
        self._phase0_end("prepare", "baseline_resume_patch", "prepare", p0)
        # the VMM stop committed the fs (DEVICE_STATE save) — pair the root
        p0 = self._phase0_begin("prepare", "baseline_store_dump", "prepare")
        fs_root = sh_out([STORE_DUMP, str(self._store()), "--branch", self._branch(), "--list"])
        fs_root = re.sub(r"^branch=\S+ root=", "", fs_root.splitlines()[0])
        self._phase0_end("prepare", "baseline_store_dump", "prepare", p0)
        p0 = self._phase0_begin("prepare", "baseline_split", "prepare")
        t2 = time.perf_counter()
        split_cmd = [MEMSNAP, "split", "--firecracker",
                     "--mem-file", str(self.sandbox / "snap-baseline.mem"),
                     "--vmstate", str(self.sandbox / "snap-baseline.vmstate"),
                     "--store", str(self._store()),
                     "--fs-root", fs_root]
        if phase0_enabled():
            r = subprocess.run(split_cmd, capture_output=True, text=True)
            manifest = r.stdout.strip()
            self._phase0_save_stderr("split-baseline", r.stderr)
        else:
            manifest = sh_out(split_cmd)
        t_split = (time.perf_counter() - t2) * 1e6
        self._phase0_end("prepare", "baseline_split", "prepare", p0)
        if not manifest.strip():
            raise RuntimeError("baseline memsnap split produced no manifest")
        (self.sandbox / "snap-baseline.mem").unlink()   # opt 3, as on the verb path
        self.mem_base = manifest.strip()
        # manifest v4: the baseline is a parentless Full — depth 0 (the
        # first Diff of the chain is depth 1; the every-N full cadence
        # counts from here).
        self.mem_depth = 0
        p0 = self._phase0_begin("prepare", "baseline_store_du", "prepare")
        baseline_store_bytes = int(sh_out(
            ["du", "-sb", str(self._store())]).split()[0])
        self._phase0_end("prepare", "baseline_store_du", "prepare", p0)
        rec = {"snap_us": int(t_snap), "split_us": int(t_split),
               "manifest": self.mem_base, "fs_root": fs_root,
               "store_bytes": baseline_store_bytes}
        (self.run_dir / "run" / "prepare-baseline.json").write_text(
            json.dumps(rec, indent=1) + "\n")

    def verb_events(self, stop):
        """Tail guest.log for ATVERB lines (serial transport)."""
        pat = re.compile(r"^ATVERB (\d+) (\w+) (\{.*\})\s*$", re.M)
        p0 = phase0_enabled()
        while not stop.is_set():
            try:
                text = (self.sandbox / "guest.log").read_text(errors="replace")
            except FileNotFoundError:
                text = ""
            matches = pat.finditer(text, self.glog_off)
            if p0:
                matches = list(matches)
            for idx, m in enumerate(matches):
                self.glog_off = m.end()
                payload = json.loads(m.group(3))
                payload["seq"] = int(m.group(1))
                payload["verb"] = m.group(2)
                if p0:
                    self._phase0_queue_depth = len(matches) - idx - 1
                yield payload
            time.sleep(0.1)

    def respond(self, req, ok, extra=None):
        if req["verb"] == "rollback" and ok:
            return  # at_verb responds after the restore, with resume_step
        # p57-val3 never-strand fix: a FAILED rollback raised before its
        # own GO (e.g. the pre-pause label guard on a vanished CAPTURED
        # label) — post the bare GO here, mirroring every other verb's
        # failure path, so the guest never blocks in wait_go. The rollback
        # did not happen; the failed verb row is the record. (Checkpoint
        # and fork failures always fell through to this GO — rollback was
        # the one no-op asymmetry.)
        line = f"GO {req['seq']} -\n".encode()
        os.write(self.fifo_fd, line)

    def start_driver(self):
        pass  # guest boots straight into the driver (guest-init.sh)

    def post_verb(self, req, m):
        """Off-verb pool work: after a checkpoint, pre-arm the serve for
        it (its store-open cost leaves the rollback path); after a
        rollback, replenish the warm FC pool. Failures only make the next
        claim colder. p57: after an async-harvest checkpoint (knob-armed),
        LAND the pending capture — the post-verb parse/apply/serialize/
        write_ref while the guest runs (the shed ~155-295 ms). NEVER
        raises: post_verb runs OUTSIDE watch_verbs' exception fence
        (harness.py), so an exception would kill the watcher and strand
        the guest (the p57-val failure) — a land failure lands in the verb
        record (land_error) and the label resolves per _land_pending. On a
        FAILED verb row (at_verb died after the capture) the land still
        runs — the store advances either way — but is stamped
        land_reason:"post-failure-land" so the record says what happened:
        the verb failed and the capture it left behind was landed after
        the failure (never a bare watermark:"landed" on a failed row).
        --defer-land: after an async-land checkpoint (knob-armed), LAND
        the mem capture's store-mutation half the same way (mem_land_*
        fields, the same post-failure-land stamping, the same never-
        raise rule — _land_pending_mem resolves failures into fields)."""
        if self._block() and req["verb"] == "checkpoint" \
                and self.pending_land == req.get("label"):
            try:
                m.update(self._land_pending(
                    "post-failure-land"
                    if m.get("status") == "failed" else None) or {})
            except Exception as e:  # noqa: BLE001 — absolute never-strand fence
                m["land_error"] = f"{type(e).__name__}: {e}"
                m["watermark"] = "captured"
        if req["verb"] == "checkpoint" and self.pending_mem_land is not None:
            # --defer-land: land BEFORE the pool work below — the serve
            # spawn reads the manifest and chunks FROM THE STORE, which
            # exist only at LANDED. Runs regardless of pool_size (the
            # land is the lineage's correctness, not a pre-arm).
            m.update(self._land_pending_mem(
                "post-failure-land"
                if m.get("status") == "failed" else None) or {})
        if not self.pool_size:
            self._phase0_flush()
            return
        t0 = time.perf_counter()
        try:
            if req["verb"] == "checkpoint":
                # RAM-free (fs-only) checkpoints carry no manifest to serve.
                if "manifest" in m and m.get("mem_watermark") != "captured":
                    self._pool_spawn_serve(m["manifest"])
                    m["serve_prearm_us"] = int((time.perf_counter() - t0) * 1e6)
                elif "manifest" in m:
                    # --defer-land: the land failed — the manifest is NOT
                    # in the store, so the serve pre-arm must skip it
                    m["pool_note"] = ("serve pre-arm skipped: the deferred "
                                      "mem land failed (see mem_land_error)")
            elif req["verb"] == "rollback":
                while len(self.pool) < self.pool_size:
                    self._pool_spawn()
                m["pool_replenish_us"] = int((time.perf_counter() - t0) * 1e6)
        except Exception as e:  # noqa: BLE001
            m["pool_note"] = f"pool work failed: {type(e).__name__}: {e}"
        self._phase0_flush()

    def at_verb(self, verb, extra):
        try:
            if verb == "checkpoint":
                try:
                    return self._checkpoint(extra["label"], extra["seq"])
                except BaseException as e:  # noqa: BLE001 — re-raised below
                    # the resume fence (p56-val): a checkpoint that raised
                    # while it held the guest Paused must leave the guest
                    # RUNNING — watch_verbs records the failed verb row and
                    # posts the GO either way, but a Paused guest could never
                    # take it. The fence is best-effort and never masks the
                    # original exception.
                    self._resume_if_paused(e, extra.get("label"))
                    raise
            if verb == "rollback":
                return self._rollback(extra["label"], extra)
            if verb == "fork":
                return self._fork(extra)
            return {"verb": verb, "latency_us": 0, "status": "failed",
                    "note": f"unknown verb {verb}"}
        finally:
            self._phase0_flush()

    def _resume_if_paused(self, exc, label=None):
        """Best-effort Resumed for a checkpoint verb that raised with the
        pause window still open (see the ckpt_paused flag). Never raises,
        never re-throws, never swallows the caller's exception — the
        original raise propagates unchanged; only the guest's state is
        repaired (or, if this PATCH also fails, loudly noted)."""
        if not self.ckpt_paused:
            return
        self.ckpt_paused = False
        p0 = self._phase0_begin("checkpoint", "resume_fence",
                                label if label is not None else "")
        try:
            self.fc("PATCH", "/vm", {"state": "Resumed"})
        except BaseException as fe:  # noqa: BLE001 — best-effort by contract
            self._phase0_end("checkpoint", "resume_fence",
                             label if label is not None else "", p0,
                             error=f"{type(fe).__name__}: {fe}")
            try:
                print(f"[ckpt-fence] resume PATCH failed too "
                      f"({type(fe).__name__}: {fe}) — guest may stay Paused "
                      f"(original verb failure: {type(exc).__name__}: {exc})",
                      flush=True)
            except BaseException:  # noqa: BLE001 — logging must not mask exc
                pass
        else:
            self._phase0_end("checkpoint", "resume_fence",
                             label if label is not None else "", p0)
            try:
                print(f"[ckpt-fence] guest resumed after a failed checkpoint "
                      f"verb: {type(exc).__name__}: {exc}", flush=True)
            except BaseException:  # noqa: BLE001 — logging must not mask exc
                pass

    def _land_guest_logs(self, text):
        # land the in-guest logs alongside the other adapters
        m = re.search(r"ASRUN_LOG_BEGIN\n(.*?)ASRUN_LOG_END",
                      text, re.S)
        if m:
            (self.run_dir / "run").mkdir(exist_ok=True)
            (self.run_dir / "run" / "steps-log.csv").write_text(m.group(1))
        m = re.search(r"ASRUN_EXECLOG_BEGIN\n(.*?)ASRUN_EXECLOG_END",
                      text, re.S)
        if m:
            (self.run_dir / "run").mkdir(exist_ok=True)
            (self.run_dir / "run" / "exec.log").write_text(m.group(1))
        elif "ASRUN_EXECLOG_BEGIN" in text:
            # a dump without its END marker = the exit-flush tail loss
            # (see wait_done) — keep the partial for forensics
            m = re.search(r"ASRUN_EXECLOG_BEGIN\n(.*)", text, re.S)
            (self.run_dir / "run").mkdir(exist_ok=True)
            (self.run_dir / "run" / "exec-log-partial.txt").write_text(
                m.group(1))

    def wait_done(self):
        t0 = time.time()
        wedge_off, dax_hits, hung_hits = 0, [], []
        while True:
            if time.time() - t0 > wait_done_timeout_s(3600):
                raise TimeoutError("guest never finished")
            try:
                text = (self.sandbox / "guest.log").read_text(errors="replace")
            except FileNotFoundError:
                text = ""
            wedge_off, d, h = _wedge_lines(text, wedge_off)
            dax_hits += d
            hung_hits += h
            if len(dax_hits) >= _WEDGE_DAXPROBE_MIN or hung_hits:
                # the wedge self-report (see _wedge_lines): fail the cell
                # with the evidence archived — the old shape burned the
                # full timeout and left the verdict to a post-hoc grep.
                # Grace first: the probe v2 stuck-reclaim watchdog dumps
                # the full guest task state ~2 s into the wedge — wait for
                # the log to go quiet (5 s) so teardown archives the dump
                # (run/guest.log), capped at 45 s.
                glog = self.sandbox / "guest.log"
                last = -1
                deadline = time.time() + 45
                while time.time() < deadline:
                    time.sleep(5)
                    try:
                        size = glog.stat().st_size
                    except FileNotFoundError:
                        size = 0
                    if size == last:
                        break
                    last = size
                try:
                    text = glog.read_text(errors="replace")
                except FileNotFoundError:
                    text = ""
                try:
                    (self.run_dir / "run" / "wedge-evidence.txt").write_text(
                        "daxprobe lines:\n" + "\n".join(dax_hits)
                        + "\nhung-task lines:\n" + "\n".join(hung_hits)
                        + "\n\nguest.log tail:\n" + text[-4000:])
                except OSError:
                    pass
                raise RuntimeError(
                    f"guest wedge self-report: {len(dax_hits)} daxprobe "
                    f"line(s), {len(hung_hits)} hung-task line(s), first: "
                    f"{(dax_hits + hung_hits)[0]!r} — evidence "
                    f"run/wedge-evidence.txt + the watchdog dump in "
                    f"run/guest.log")
            if "ASRUN_DONE" in text:
                self._land_guest_logs(text)
                return
            with self._fc_state_lock:
                fc_proc = self.fc_proc
                fc_exited = fc_proc is not None and fc_proc.poll() is not None
                fc_pid = fc_proc.pid if fc_proc is not None else None
                fc_returncode = fc_proc.returncode if fc_proc is not None else None
                act = self.act
            if fc_exited:
                if "ASRUN_LOG_END" in text:
                    # the guest's last serial bytes (the exec-log tail /
                    # EXECLOG_END / ASRUN_DONE / the reboot error line)
                    # died in the tty buffer at reboot — 2026-08-26 v16
                    # django fanout: the driver was done (steps-log
                    # complete), wait_done spun 29 min to the gate timeout
                    # because ASRUN_DONE never landed, and the old "reboot"
                    # guard never matched ("reboot=k" is on every boot's
                    # kernel command line). The counted record
                    # (steps-log.csv) is intact: proceed, but LOUDLY.
                    print("wait_done: FC exited with ASRUN_DONE lost in "
                          "the exit flush — steps-log intact, proceeding "
                          "(serial tail loss)", flush=True)
                    self._land_guest_logs(text)
                    return
                tail = text[-2000:]
                raise RuntimeError(
                    f"FC exited early rc={fc_returncode} pid={fc_pid} "
                    f"act={act}, guest.log tail:\n{tail}")
            time.sleep(1)

    def teardown(self):
        self._kill_active()
        if self.pooled_serve and self.pooled_serve["proc"].poll() is None:
            self.pooled_serve["proc"].kill()
        self.pooled_serve = None
        for e in self.pool:                      # warm-pool entries
            if e["fc"].poll() is None:
                e["fc"].kill()
            try:
                os.close(e["fifo_fd"])
            except OSError:
                pass
        self.pool = []
        if self.fifo_fd is not None:
            os.close(self.fifo_fd)
            self.fifo_fd = None
        # logs land in the run dir for forensics; the sandbox itself goes
        import shutil
        for f in ("guest.log", "nydusd.log", "fc.log", "cfg.json"):
            src = self.sandbox / f
            if src.exists():
                try:
                    shutil.copy2(src, self.run_dir / "run" / f)
                except OSError:
                    pass
        # Phase 16 census streams: the offline join reads them, and the
        # sandbox rmtree below would take them with it
        if self._census():
            for cj in (self.sandbox / "census").glob("census-*.jsonl"):
                try:
                    shutil.copy2(cj, self.run_dir / "run" / cj.name)
                except OSError:
                    pass
        # serve logs: forensics for the memserve restore path
        for slog in self.sandbox.rglob("serve.log"):
            try:
                rel = slog.parent.name
                shutil.copy2(slog, self.run_dir / "run" / f"serve-{rel}.log")
            except OSError:
                pass
        if phase0_enabled():
            self._phase0_archive_nydusd_stderr()
        from adapters_git import collect_coverage_probes
        collect_coverage_probes(self.run_dir)
        if os.environ.get("AGENTVFS_FC_KEEP"):
            return  # debug: keep the sandbox (stores, snaps, serve logs)
        shutil.rmtree(self.sandbox, ignore_errors=True)
        if self._store_base and not cumulative_enabled():
            # 17-F1: the relocated store lives outside the sandbox — take
            # its per-cell dir down with it (tmpfs bytes are RAM).
            # Cumulative mode keeps the store: it is the metric's subject.
            shutil.rmtree(Path(self._store_base) / str(os.getpid()),
                          ignore_errors=True)

    # --------------------------------------------- cumulative store (metric)
    def cumulative_store_paths(self):
        return [self._store()] if cumulative_enabled() else []

    def cumulative_store_split(self):
        """fs = the CAS objects pack; mem = the memsnap pack; meta.log and
        the index snaps ride the total only (shared overhead)."""
        if not cumulative_enabled():
            return None, None, None
        s = self._store()
        return (du_bytes(s / "data.pack"), du_bytes(s / "mem.pack"),
                "fs=data.pack; mem=mem.pack; meta.log+index snaps ride total only")

    # ---------------------------------------------------------- verbs
    @staticmethod
    def _sparse_pages(path):
        """Present 4 KiB pages in a (sparse) mem file, via SEEK_DATA —
        the Diff snapshot's dirty-page count."""
        try:
            fd = os.open(path, os.O_RDONLY)
        except OSError:
            return None
        try:
            size = os.path.getsize(path)
            off = data = 0
            while off < size:
                try:
                    d = os.lseek(fd, off, os.SEEK_DATA)
                except OSError:
                    break
                try:
                    h = os.lseek(fd, d, os.SEEK_HOLE)
                except OSError:
                    h = size
                data += h - d
                off = h
            return data // 4096
        finally:
            os.close(fd)

    @staticmethod
    def _live():
        """Live split (p46/p47): RAM-bearing checkpoints split straight
        from the paused FC process's guest_mem memfd — no mem file is
        written or read. Default ON on the fs arm since §4af; default ON
        on the BLOCK arm since the p62 armed-bundle flip (§4ar): the
        bundle (live + capture_dir + lazy_build) passed gate24 c46 twice
        on evidence (med 455/534 vs the frozen 900, max 652/629 vs 1100;
        net wall 1010/1048 s — the fastest live-ON ever recorded) with
        the consumer sweep green (gate25/p27 armed PASS, §4aq) — closing
        the p53 resolution's veto (its three failed live-default runs and
        five falsified mechanisms stay stamped verbatim in gate24's
        header, never retconned). =0 opts out to the stock file path
        exactly on either arm. Requires the patched vendored FC
        (state-only snapshots); an unpatched binary dies loudly at the
        first checkpoint (intended: the default surfaces it
        immediately)."""
        v = os.environ.get("AGENTVFS_FC_LIVE")
        if v is not None:
            return v not in ("0", "false", "off")
        return True

    @staticmethod
    def _live_fadv():
        """p51 cache mitigation (live mode only, MEASURED OUT — default OFF;
        =1 opts in): fadvise(POSIX_FADV_DONTNEED) on the store's pack files
        right after each live checkpoint commits. The p51 spike FALSIFIED
        the cache-pressure hypothesis it was built for: the tail-harvest
        inflation rides the daemon's parse/serialize residual (a one-per-cell
        cold re-fault of the daemon's working set after the first 4 GiB live
        walk), not store-append cache pressure — fadvise first-tails
        688–1759 ms, within noise of unfixed live. Kept as the recorded
        opt-in knob. Mechanism notes: DONTNEED drops only CLEAN pages (the
        split's MemStore::commit fsyncs before we get here). GUARDRAIL: never
        the guest_mem memfd or any mapping of it — shmem has no backing file
        and DONTNEED on it has drop/swap semantics; only store files."""
        v = os.environ.get("AGENTVFS_FC_LIVE_FADV")
        return v is not None and v not in ("0", "false", "off")

    def _fadvise_store(self):
        """Drop the store packs' clean page cache (p51). Errors are logged
        and swallowed: a failed fadvise must never fail a checkpoint."""
        dropped = 0
        try:
            for name in ("mem.pack", "data.pack", "meta.log"):
                p = self._store() / name
                try:
                    fd = os.open(p, os.O_RDONLY)
                except OSError:
                    continue
                try:
                    os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
                    dropped += 1
                except OSError:
                    pass
                finally:
                    os.close(fd)
        except Exception:  # noqa: BLE001 — advisory, never fatal
            pass
        return dropped

    @staticmethod
    def _live_rewarm():
        """p52 re-warm (live BLOCK-arm checkpoints only; MEASURED OUT —
        default OFF, =1 opts in): syncfs the store's pack files right
        after each live checkpoint commits, OFF the pause. Built for the
        dirty-writeback hypothesis (the first tail-harvest's residual as
        the harvest's ~73 MB of store appends riding the queue the live
        split just loaded) — p52's dedicated A/B (out/p52-rewarm)
        FALSIFIED it: warm first-tails [541, 1049, 2064] vs live
        [366, 1973, 1597] (overlapping; max unchanged), the syncfs itself
        costs only 48–148 ms, and a LATE tail inflated too (2255 ms at
        live-3 c3) — the excursion is not first-rollback-bound. The class
        is a recurring, bursty host-level stall that live mode makes more
        frequent but does not own; magnitudes 0.4–4.1 s across p50/p51/p52.
        Kept as the recorded opt-in knob."""
        v = os.environ.get("AGENTVFS_FC_LIVE_REWARM")
        return v is not None and v not in ("0", "false", "off")

    def _rewarm_store(self):
        """syncfs each store pack (p52). Advisory: a failed sync never
        fails a checkpoint. Returns elapsed us."""
        t0 = time.perf_counter()
        try:
            for name in ("mem.pack", "data.pack", "meta.log"):
                try:
                    fd = os.open(self._store() / name, os.O_RDONLY)
                except OSError:
                    continue
                try:
                    os.syncfs(fd)
                finally:
                    os.close(fd)
        except Exception:  # noqa: BLE001 — advisory, never fatal
            pass
        return int((time.perf_counter() - t0) * 1e6)

    @staticmethod
    def _live_prefault():
        """p56 in-pause pre-fault (live Diffs only; default ON, FAIL-
        CLOSED since the p56-val flip — AGENTVFS_FC_LIVE_PREFAULT=
        0/false/off restores the legacy proceed-anyway opt-out): close
        the p49 stale-inherit hole. A guest page re-dirtied then swapped
        out before the pause is mincore-absent at the split, and absent
        slots inherit the parent manifest's chunk hash — the child
        silently carries STALE parent bytes. The live checkpoint runs
        `memsnap prefault-plan` (the safe absent set: mincore-absent ∩
        pagemap-swapped, memfd-offset→GPA translated, size-gated) and
        asks the patched FC to fault it resident via
        PUT /vm/pre-fault-memory (KVM_PRE_FAULT_MEMORY) BETWEEN the
        state-only create and the split; the split's own walk_live_pages
        mincore is then the re-walk. A skipped prefault (any non-empty
        prefault_skipped) fails the checkpoint before the split — the
        verb's resume fence returns the guest to Resumed and the failed
        verb row carries the reason. NOT to be confused with the §10
        guest-side AGENTVFS_FC_PREFAULT (asprefault) knob — different
        layer, different lever."""
        v = os.environ.get("AGENTVFS_FC_LIVE_PREFAULT")
        if v is not None:
            return v not in ("0", "false", "off")
        return True

    def _prefault_live(self, memfd, label=None):
        """p56: run the pre-fault leg (see _live_prefault). Census
        (`memsnap prefault-plan`, diagnostics on stderr) →, when the plan
        names any range, PUT /vm/pre-fault-memory on the same curl
        channel snapshot/create uses. The census runs as the ADAPTER's
        child = FC's SIBLING: under yama=1 it can neither pidfd_getfd the
        memfd nor open /proc/<pid>/pagemap, so the adapter brokers BOTH —
        the memfd already brokered by _live_memfd, the pagemap opened
        here (the ancestor may) — passing them with pass_fds, the same
        brokering shape the live split itself uses. p56c: the smaps fd is
        brokered the same way (the per-VM swap gate reads the guest_mem
        VMAs' Swap: sum out of /proc/<pid>/smaps — yama=1 denies the
        sibling the open there too). The leg itself never raises — a
        tripped size gate or failed census (plan exit != 0), an absent
        KVM capability or FC built before the pre-fault patch (the API
        answers with the Error envelope instead of the empty 204) — the
        reason lands in prefault_skipped and the fields come back; the
        CALLER fails closed on any non-empty prefault_skipped (the
        checkpoint dies BEFORE the split: a skipped prefault means a
        re-dirtied page can be out of RAM and would inherit stale parent
        chunk bytes — never silent, and the verb's resume fence returns
        the guest to Resumed; =0 is the legacy proceed-anyway opt-out).
        Only a proven-safe abstention (p56b/p56c swap-clean) or an
        armed-and-faulted plan reaches the split. Returns the verb-record
        fields; prefault_us spans census + PUT."""
        t0 = time.perf_counter()
        ranges = []
        skipped = None
        proof = None
        pagemap = None
        smaps = None
        try:
            pagemap = os.open(f"/proc/{self.fc_proc.pid}/pagemap",
                              os.O_RDONLY)
            smaps = os.open(f"/proc/{self.fc_proc.pid}/smaps",
                            os.O_RDONLY)
            r = subprocess.run(
                [MEMSNAP, "prefault-plan", "--firecracker",
                 "--pid", str(self.fc_proc.pid),
                 "--memfd-fd", str(memfd),
                 "--mem-size",
                 str(self._machine_cfg()["mem_size_mib"] * 1024 * 1024),
                 "--pagemap-fd", str(pagemap),
                 "--smaps-fd", str(smaps),
                 # the parent union: the p56 measured divergence — EPT-
                 # dirtied pages reclaim to a CLEAN FC-PTE unmap (no bit
                 # 62), so the parent's non-zero chunks must scope them.
                 # Only reached when mem_base exists (the not-full guard
                 # at the call site).
                 "--parent-manifest", self.mem_base,
                 "--store", str(self._store())],
                pass_fds=(memfd, pagemap, smaps),
                capture_output=True, text=True, check=False)
            p0_pf_name = (f"prefault-plan-{label}" if label
                          else "prefault-plan")
            self._phase0_save_stderr(p0_pf_name, r.stderr)
            if r.returncode != 0:
                # nonzero = the size gate tripped or the census failed —
                # recorded here; the caller fails the checkpoint CLOSED
                # before the split (the fail-closed contract)
                skipped = f"plan-exit-{r.returncode}: {r.stderr.strip()[:200]}"
            else:
                try:
                    ranges = json.loads(r.stdout).get("ranges") or []
                except ValueError:
                    skipped = f"plan-not-json: {r.stdout.strip()[:200]}"
                # p56b/p56c: the plan's stderr carries the swap-evidence
                # proof — proof=swap-clean scope=<global|guest> (empty
                # plan, exit 0) means that counter was at/below the
                # floor: no re-dirtied guest page can be out of RAM, so
                # abstaining is PROVEN-safe (prefault_skipped stays
                # None, the proof field records why, the scope kept as
                # swap-clean vs swap-clean-guest). Anything else (census
                # ran: proof=swap-in-use, or no marker at all) keeps the
                # old field semantics.
                if skipped is None and "proof=swap-clean scope=global" in r.stderr:
                    proof = "swap-clean"
                elif skipped is None and "proof=swap-clean scope=guest" in r.stderr:
                    proof = "swap-clean-guest"
        except Exception as e:  # noqa: BLE001 — recorded; caller fails closed
            skipped = f"plan-failed: {e}"
        finally:
            for fd in (pagemap, smaps):
                if fd is not None:
                    try:
                        os.close(fd)
                    except OSError:
                        pass
        if skipped is None and ranges:
            resp = self.fc("PUT", "/vm/pre-fault-memory",
                           {"ranges": ranges})
            if resp.strip():
                # 204 is empty on success; ANY body is the Error envelope
                # — CapabilityMissing, NotGuestRam, or the unknown path on
                # an unpatched binary. Recorded; the caller fails the
                # checkpoint closed before the split.
                skipped = f"api-error: {resp.strip()[:200]}"
        return {
            "prefault_us": int((time.perf_counter() - t0) * 1e6),
            "prefault_ranges": len(ranges),
            "prefault_pages": sum(x.get("size", 0) for x in ranges) // 4096,
            "prefault_skipped": skipped,
            # null unless a p56b/p56c swap-clean proof fired (distinct
            # from a None skipped: proven-safe abstention vs
            # armed-and-faulted vs accepted-risk skip, which keeps
            # prefault_skipped set); "swap-clean" = the global counter,
            # "swap-clean-guest" = the guest_mem VMAs' own smaps sum
            # (p56c, this host's standing daemon swap makes this the
            # one that fires here)
            "prefault_proof": proof,
        }

    @staticmethod
    def _async_harvest():
        """p57 block-arm async harvest (default OFF, =1 opts in — the
        LIVE_FADV/REWARM/PREFAULT opt-in family): split the block arm's
        checkpoint verb at the freeze point. In-verb (pause+freeze window)
        = POST /agentvfs/block/capture only — the durable sparse copy (the
        CAPTURED watermark; measured 9-52 ms). Post-verb, while the guest
        runs = POST /agentvfs/block/land (parse+apply+serialize+write_ref+
        finish — the LANDED watermark), driven by the post_verb hook. The
        spec's honest accounting: the verb sheds ~155-295 ms (parse 129-206
        + apply 10-59 + verb-proper 16-31); rollback walls do NOT improve
        (the tail's harvest is capture+land-inside-the-verb by design —
        the delta needs the landed before-tree). Durability semantics
        weaken knowingly (spec p57 hazard 4): between CAPTURED and LANDED
        a checkpoint label is durable-as-a-copy but not rollback-able; the
        daemon force-lands under the control mutex at every rollback/fork/
        branch_select/next-commit boundary (hazard 2/3), and a host crash
        in the window means the checkpoint never existed (CAS untouched;
        the orphaned .copy-* is loudly discarded at daemon restart). The
        verb record carries watermark fields ONLY when the knob is armed,
        so default-off records stay byte-identical."""
        v = os.environ.get("AGENTVFS_FC_ASYNC_HARVEST")
        return v is not None and v not in ("0", "false", "off")

    @staticmethod
    def _async_land():
        # --defer-land two-phase live split (fs-arm mem side; the block
        # arm never takes this path — its p57 async harvest owns the
        # two-phase split there): a knob-armed live Diff's capture runs
        # in-pause and mutates the store NOT AT ALL; the store-mutation
        # half (pack appends, fsyncs, envelope commit, index merge) lands
        # post-resume from post_verb (see _land_pending_mem and the
        # module header). Default ON on the fs arm (the _track_dirty
        # fallthrough); AGENTVFS_FC_ASYNC_LAND=0 opts out to the
        # byte-identical sync split.
        v = os.environ.get("AGENTVFS_FC_ASYNC_LAND")
        if v is not None:
            return v not in ("0", "false", "off")
        return not FcAgentvfsAdapter._block()

    @staticmethod
    def _land_at_resume():
        # p109: trigger the pending defer-land the moment the guest RESUMES
        # instead of waiting for post_verb — the land's store mutation is
        # guest-independent by construction, so the resume→GO bookkeeping
        # window is free overlap. The boundary force-lands (rollback/fork/
        # next-checkpoint) and the adapter-death EOF already cover every
        # early-trigger failure shape; promotion still happens only at
        # LANDED in _land_pending_mem. Default ON; =0 restores the
        # post_verb trigger.
        v = os.environ.get("AGENTVFS_FC_LAND_AT_RESUME")
        if v is not None:
            return v not in ("0", "false", "off")
        return True

    def _trigger_land_mem(self):
        """p109: idempotent land trigger — write `land` to the blocked
        split proc's stdin and close it. Safe to call twice (the second
        write hits a closed pipe and is swallowed; bare EOF lands the
        capture regardless), safe on a dead proc."""
        if self.pending_mem_land is None:
            return
        proc = self.pending_mem_land[2]
        try:
            proc.stdin.write("land\n")
            proc.stdin.close()
        except (BrokenPipeError, OSError, ValueError):
            pass  # a dead proc's pipe — EOF landed it either way

    def _land_pending(self, note=None):
        """p57: land the pending capture (CAPTURED -> LANDED) via the
        daemon verb — parse/apply/serialize/write_ref/finish under the
        daemon's control mutex. Promotes the label's ckpt_root entry (set
        only at LANDED, per the watermark contract). Returns the land
        fields, or None when nothing is pending (idempotent).

        NEVER raises (the p57-val lesson): post_verb runs OUTSIDE the
        harness watcher's exception fence, so an exception here kills the
        watcher and strands the guest mid-dig. A failed land resolves the
        label honestly instead — probe the status verb, which serializes
        BEHIND the in-flight land on the daemon's control mutex (so it
        observes the land's COMPLETED state, never a torn one):
        pending_capture set = a transport-class failure with the capture
        still held — keep the label pending, the next boundary force-lands;
        pending gone + last_landed_seq == this label's capture seq = the
        daemon COMPLETED the land the POST lost (the p57-val3 stress race)
        — re-base the trackers off the daemon's truth, the label IS
        landed (land_state:"landed-by-daemon"); anything else (probe
        empty, seq mismatch, both fields absent after a restart) = the
        capture was discarded or the daemon restarted — crash-in-CAPTURED:
        the checkpoint never existed, drop the label loudly. Worst case =
        a failed verb record; the guest always gets its GO."""
        if not self.pending_land:
            return None
        label = self.pending_land
        t0 = time.perf_counter()
        try:
            rep = json.loads(self.api(
                "POST", "/api/v2/agentvfs/block/land") or "{}")
            root = rep.get("root")
            if not root:
                raise RuntimeError(f"async-harvest land verb failed: {rep}")
        except Exception as e:  # noqa: BLE001 — never raise out of post_verb
            try:
                st = json.loads(self.api(
                    "GET", "/api/v2/agentvfs/status") or "{}")
            except Exception:  # noqa: BLE001 — diagnostics only
                st = {}
            out = {
                "land_error": f"{type(e).__name__}: {str(e)[:300]}",
                # the verb record's watermark stays honest: the label is
                # CAPTURED until a land provably completed
                "watermark": "captured",
                "land_us": int((time.perf_counter() - t0) * 1e6),
            }
            if note:
                out["land_reason"] = note
            seq = self.pending_capture_seq
            if st.get("pending_capture") is not None:
                # the daemon still holds a pending capture (transport-class
                # failure) — keep the label pending; the next boundary
                # force-lands (or fails loudly inside the verb fence)
                out["land_state"] = (
                    f"daemon-pending (seq {st.get('pending_capture')}); "
                    "the next boundary force-lands")
            elif seq is not None and st.get("last_landed_seq") == seq \
                    and st.get("last_landed_root"):
                # p57-val3 fix: the daemon COMPLETED this label's land —
                # the transport died, the land didn't. The probe ran after
                # the land (control-mutex serialization), so
                # pending_capture is already None; the seq match against
                # the daemon's own last_landed recording is the proof.
                # Re-base every tracker off the daemon's truth.
                root = st["last_landed_root"]
                self.pending_land = None
                self.pending_capture_seq = None
                self.landed_root = root
                self.ckpt_root[label] = root
                out.update({
                    "watermark": "landed",
                    "land_root": root,
                    "land_state": (
                        f"landed-by-daemon (the land POST failed after the "
                        f"daemon completed capture #{seq}'s land — seq "
                        "match; trackers re-based off the daemon status)"),
                })
            else:
                # nothing pending daemon-side and no seq match: the capture
                # was discarded (failed land) or the daemon restarted (the
                # last_landed recording is process state — absent on a
                # fresh daemon) — the checkpoint never existed. Drop the
                # label loudly; a rollback targeting it fails at the
                # pre-pause verb fence, and the failed verb still gets its
                # GO (respond's never-strand fence, the p57-val3 fix).
                self.pending_land = None
                self.pending_capture_seq = None
                out["land_state"] = (
                    "vanished (nothing pending daemon-side and no "
                    "last-landed seq match — discarded by a failed land or "
                    "a restart; the checkpoint never existed)")
            return out
        self.pending_land = None
        self.pending_capture_seq = None
        self.landed_root = root
        self.ckpt_root[label] = root
        out = {
            "land_us": int((time.perf_counter() - t0) * 1e6),
            "land_root": root,
            "watermark": "landed",
        }
        if note:
            out["land_reason"] = note
        if rep.get("harvest"):
            out["land_harvest"] = rep["harvest"]
        return out

    def _force_land(self, note):
        """p57: adapter-side force-land (racing rollback/fork paths): land
        the pending capture BEFORE the boundary proceeds. The daemon also
        force-lands under its control mutex (belt and braces — the
        adapter-side land keeps the label bookkeeping truthful and the
        land_us metric attributed to the right verb record); a no-op when
        nothing is pending. Returns the land fields for the record or
        None."""
        if not self.pending_land:
            return None
        return self._land_pending(note)

    def _land_pending_mem(self, reason=None):
        """--defer-land (fs-arm mem side, the p57 _land_pending
        analogue): land the pending capture's store-mutation half — the
        pack appends, fsyncs, the envelope commit, the index merge —
        POST-resume, while the guest runs. The split proc has blocked on
        stdin since its `captured <mhash>` line; a `land` line + stdin
        close triggers it (bare EOF works too — adapter death lands the
        capture, so a crash strands no pending state: the next process
        simply never sees the manifest promoted). On success the lineage
        promotes HERE (ckpt_manifest[label] + mem_base), never in-verb:
        the mhash is final at capture, but the store objects exist only
        at LANDED. Returns the land fields, or None when nothing is
        pending (idempotent).

        NEVER raises (the p57 post_verb never-strand lesson): a failed
        land — nonzero rc, a mismatched/absent `landed` line, the wait
        timing out (killed on expiry) — leaves the store consistent (the
        land is torn-tail-safe) but the checkpoint lost: record
        mem_land_error + mem_watermark:"captured", kill/reap the proc,
        clear the tracker WITHOUT promoting — the lineage stays at the
        previous manifest and the next Diff chains past the lost
        checkpoint (sound)."""
        if self.pending_mem_land is None:
            return None
        # the 4th slot is the CAPTURE-time depth (full/flatten/knob-off 0,
        # sparse Diff parent+1) — the land promotes it directly, no
        # manifest-head spawn on this path
        label, mhash, proc, capture_depth, runtime_prepared = self.pending_mem_land
        t0 = time.perf_counter()
        try:
            self._trigger_land_mem()  # idempotent; p109 may have fired it at resume
            proc.wait(timeout=600)
            landed = None
            for ln in proc.stdout.read().splitlines():
                if ln.startswith("landed "):
                    landed = ln[len("landed "):].strip()
            err = proc.stderr.read()
            self._phase0_save_stderr(f"split-{label}", err)
            if proc.returncode != 0 or landed != mhash:
                raise RuntimeError(
                    f"mem land failed (rc={proc.returncode}, "
                    f"landed={landed!r}): {err.strip()[:500]}")
        except Exception as e:  # noqa: BLE001 — never raise out of post_verb
            try:
                proc.kill()
            except OSError:
                pass
            try:
                proc.wait(timeout=30)   # reap the killed/expired proc
            except Exception:  # noqa: BLE001 — reap best-effort
                pass
            self.pending_mem_land = None
            out = {
                "mem_land_error": f"{type(e).__name__}: {str(e)[:300]}",
                # the watermark stays honest: the label is CAPTURED until
                # a land provably completed
                "mem_watermark": "captured",
                "mem_land_us": int((time.perf_counter() - t0) * 1e6),
            }
            if reason:
                out["mem_land_reason"] = reason
            return out
        if runtime_prepared is not None:
            p0_pub = self._phase0_begin("checkpoint", "runtime_publish", label,
                                        where="post_verb_land")
            try:
                self._runtime_publish(runtime_prepared, mhash)
                self._phase0_end("checkpoint", "runtime_publish", label,
                                 p0_pub)
            except Exception as e:  # noqa: BLE001 — post_verb must not strand the guest
                self._phase0_end("checkpoint", "runtime_publish", label,
                                 p0_pub,
                                 error=f"{type(e).__name__}: {str(e)[:200]}")
                self.pending_mem_land = None
                out = {
                    "mem_land_error": f"runtime publish: {type(e).__name__}: {str(e)[:300]}",
                    "mem_watermark": "captured",
                    "mem_land_us": int((time.perf_counter() - t0) * 1e6),
                }
                if reason:
                    out["mem_land_reason"] = reason
                return out
        self.ckpt_manifest[label] = mhash
        self.mem_base = mhash
        # manifest v4: the landed Diff's depth is the capture-time one —
        # the mhash the land just made durable is exactly the capture's
        # final mhash (the `landed` line matched it above), so the depth
        # the capture computed for that body is its real depth. A failed
        # land never reaches this line: depth stays at the previous
        # manifest exactly as mem_base does. (No manifest-head spawn on
        # this hot path; the head query is for history manifests — see
        # _mem_depth_promote.)
        self.mem_depth = capture_depth
        self.pending_mem_land = None
        out = {
            "mem_land_us": int((time.perf_counter() - t0) * 1e6),
            "mem_watermark": "landed",
        }
        if reason:
            out["mem_land_reason"] = reason
        return out

    def _force_land_mem(self, reason):
        """--defer-land: adapter-side force-land at a rollback/fork/
        next-checkpoint boundary (the p57 _force_land analogue): the
        boundary consumes the store/lineage, so a pending capture's land
        must complete first — the reason rides the verb record. A no-op
        when nothing is pending. Returns the land fields or None."""
        if self.pending_mem_land is None:
            return None
        return self._land_pending_mem(reason)

    def _async_pairing_preflight(self):
        """p57 round-2 fix (p57-val2, verb 3 of every reset dig): the
        hazard-4 pairing/watermark check, run BEFORE the checkpoint verb
        pauses the VM. Both facts it compares are pre-pause facts — the
        store ref (no verb of ours has touched the tree since the last
        one completed) and the tracker — so raising here leaves the VM
        RUNNING: the watcher's fence records the failed verb and respond
        still posts the guest's GO (never a paused-guest strand, the
        round-2 violation). Three honest states:
        (a) ref == the last landed root (the tree is unchanged since the
            last land) — proceed;
        (b) ref == a root this adapter recorded at some label's own land —
            a rollback/restore to c_k heads the branch ref at c_k's root
            BY CONSTRUCTION (swap_tree's write_ref), so this is accounted
            history, not a lost land: re-base the tracker and proceed
            (the rollback paths re-base eagerly; this is the self-healing
            net for any path that does not);
        (c) anything else — the genuine land-lost alarm stays LOUD.
        Returns {"rebase": root|None, "land_retry": fields|None} for the
        verb record (the outcomes are visible, never silent)."""
        out = {"rebase": None, "land_retry": None}
        if self.pending_land:
            # a leftover CAPTURED label (a transport-failed land with the
            # daemon still holding the capture) must resolve HERE: the
            # capture verb's latest-only guard would force-land it blind
            # to the adapter and the label's ckpt_root would never promote
            # (a later rollback to it would be blind). Pre-pause, so a
            # refusal strands nothing.
            out["land_retry"] = self._land_pending("checkpoint-retry")
            if out["land_retry"].get("land_error") and self.pending_land:
                raise RuntimeError(
                    f"async checkpoint: label {self.pending_land} is still "
                    "CAPTURED daemon-side after a land retry — refusing to "
                    "capture over it (the next boundary force-lands): "
                    f"{out['land_retry']['land_error']}")
        if self.landed_root is None:
            return out  # nothing landed on this lineage yet — nothing to pair
        ref = json.loads(self.api(
            "GET", "/api/v2/agentvfs/status") or "{}").get("head")
        if ref is None:
            raise RuntimeError(
                "async checkpoint: the daemon status carries no head to "
                "pair against (daemon down or malformed status)")
        if ref == self.landed_root:
            return out  # (a) the tree is unchanged since the last land
        if ref in self.ckpt_root.values():
            # (b) re-base: the ref is a root this adapter itself recorded
            # at a label's land — the rollback/restore target
            self.landed_root = ref
            out["rebase"] = ref
            return out
        # (c) the genuine land-lost alarm (spec hazard 4) — loud, pre-pause
        raise RuntimeError(
            f"async checkpoint: store ref {ref} is neither the last landed "
            f"root {self.landed_root} nor any recorded checkpoint root "
            "(a land was lost)")

    def _manifest_head_info(self, manifest, store=None):
        """Manifest v4 (the sparse firecracker Diff form): read a landed
        manifest's REAL head (version/depth/parent) via the memsnap CLI's
        manifest-head probe — a body-head read, no page-map expansion and
        no parent-chain walk. The depth consumer at every land/restore/
        fork boundary: restore targets are history labels, so a checkpoint
        count would guess wrong; the manifest itself cannot."""
        cmd = [MEMSNAP, "manifest-head", str(manifest),
               str(store or self._store())]
        if phase0_enabled():
            r = subprocess.run(cmd, capture_output=True, text=True)
            head = r.stdout.strip()
            self._phase0_save_stderr(f"manifest-head-{str(manifest)[:12]}",
                                     r.stderr)
        else:
            head = sh_out(cmd)
        info = json.loads(head)
        if info["version"] not in (3, 4):
            raise RuntimeError(
                f"manifest-head: {manifest} is version {info['version']} — "
                "not a firecracker snapshot")
        return info

    def _full_every(self):
        """AGENTVFS_FC_FULL_EVERY: a DENSE FULL MANIFEST FLATTEN every N
        generations of sparse-Diff depth — the adapter-side bound on the
        v4 parent chain. NOT a parentless Full: the checkpoint still
        chains against mem_base (same inheritance, same dirty bitmap);
        only the split's format flips to self-contained dense v3
        (AGENTVFS_MEM_SPARSE=0 in the split process), which cuts the
        chain and resets the depth to 0. The Rust resolver enforces its
        own hard cap at 64 regardless. Default 16; 0 disables the
        cadence (chains then end at the resolver cap, loudly)."""
        raw = os.environ.get("AGENTVFS_FC_FULL_EVERY")
        if raw is None:
            return 16
        n = int(raw)
        if n < 0:
            raise RuntimeError(f"AGENTVFS_FC_FULL_EVERY={raw} must be >= 0")
        return n

    @staticmethod
    def _sparse_enabled():
        """AGENTVFS_MEM_SPARSE as the Rust split reads it: 0/off/false
        (case-insensitive) disable the sparse form; unset or any other
        value keeps it on. Used for the capture-time depth bookkeeping —
        a globally-disabled knob makes every Diff a dense v3 (depth 0),
        so no chain can grow even without the cadence."""
        v = os.environ.get("AGENTVFS_MEM_SPARSE")
        if v is None:
            return True
        return v.lower() not in ("0", "off", "false")

    def _mem_depth_promote(self, manifest):
        """Refresh `mem_depth` from the manifest's REAL head (manifest v4
        carries the parent-chain depth in-band; a v3 full is 0). Called at
        every LANDED promotion — sync checkpoint land, defer-land success,
        restore/rollback claim, fork — so the full cadence and the
        next Diff's expected depth track the actual lineage, never a
        checkpoint count. A FAILED land never reaches here: mem_base and
        mem_depth stay at the previous manifest together."""
        self.mem_depth = int(self._manifest_head_info(manifest)["depth"])
        return self.mem_depth

    def _live_memfd(self):
        """Broker the active FC process's guest_mem memfd (Leg 2, p46):
        parse /proc/<fc-pid>/maps for the guest_mem regions (the tiling
        rule — must cover [0, mem_size) exactly, one inode), then
        pidfd_open+pidfd_getfd the memfd. The ADAPTER (ancestor of both
        FC and memsnap) is the only role yama ptrace_scope=1 permits; a
        sibling memsnap cannot do this itself (p46 Leg 0: sibling
        pidfd_getfd → EPERM, /proc/mem → EACCES). Any failure dies loudly
        — never a silent file-path fallback."""
        assert self.fc_proc is not None and self.fc_proc.poll() is None
        pid = self.fc_proc.pid
        mem_size = self._machine_cfg()["mem_size_mib"] * 1024 * 1024
        spans = []
        for line in Path(f"/proc/{pid}/maps").read_text().splitlines():
            cols = line.split()
            if len(cols) < 6 or " ".join(cols[5:]) != "/memfd:guest_mem (deleted)":
                continue
            lo, hi = (int(x, 16) for x in cols[0].split("-"))
            spans.append((int(cols[2], 16), hi - lo, int(cols[4])))
        if not spans:
            raise RuntimeError(
                f"live split: no /memfd:guest_mem mappings in /proc/{pid}/maps "
                "(guest RAM is not memfd-backed — no vhost-user device?)")
        if len({s[2] for s in spans}) != 1:
            raise RuntimeError("live split: guest_mem maps span multiple inodes")
        spans.sort()
        tiled = 0
        for off, ln, _ in spans:
            if off != tiled:
                raise RuntimeError(
                    f"live split: guest_mem regions do not tile [0, "
                    f"{mem_size}) exactly (offset {off:#x}, want {tiled:#x})")
            tiled += ln
        if tiled != mem_size:
            raise RuntimeError(
                f"live split: guest_mem regions tile {tiled} bytes, "
                f"expected mem_size {mem_size}")
        fdno = None
        for ent in os.listdir(f"/proc/{pid}/fd"):
            try:
                if os.readlink(f"/proc/{pid}/fd/{ent}") == "/memfd:guest_mem (deleted)":
                    fdno = int(ent)
                    break
            except OSError:
                continue
        if fdno is None:
            raise RuntimeError(f"live split: no guest_mem fd in /proc/{pid}/fd")
        pidfd = _sys_pidfd_open(pid)
        try:
            memfd = _sys_pidfd_getfd(pidfd, fdno)
        except OSError as e:
            raise RuntimeError(
                f"live split: pidfd_getfd(fc={pid}, fd={fdno}) failed: "
                f"{e}") from e
        finally:
            os.close(pidfd)
        st = os.fstat(memfd)
        if st.st_size != mem_size or st.st_ino != spans[0][2]:
            os.close(memfd)
            raise RuntimeError(
                f"live split: brokered memfd mismatch (size {st.st_size}, "
                f"ino {st.st_ino}; want {mem_size}, {spans[0][2]})")
        return memfd

    @staticmethod
    def _live_present_pages(memfd, mem_size):
        """mincore census over a RO MAP_SHARED mapping of the brokered
        memfd (the live walk's present set — Leg 2's diff_pages analogue;
        read-only, so the guest's memory is untouched)."""
        prot, flags = 1, 1            # PROT_READ, MAP_SHARED
        page = 4096
        addr = _libc.mmap(None, mem_size, prot, flags, memfd, 0)
        if addr in (None, -1):
            raise RuntimeError("live census: mmap failed")
        try:
            n = mem_size // page
            vec = (_U8 * n)()
            if _libc.mincore(ctypes.c_void_p(addr), mem_size, vec) != 0:
                raise RuntimeError("live census: mincore failed")
            return sum(1 for b in vec if b & 1)
        finally:
            _libc.munmap(ctypes.c_void_p(addr), mem_size)

    def _checkpoint(self, label, seq):
        if self.ckpt_fs_only:
            return self._checkpoint_fs_only(label, seq)
        p0_ckpt = self._phase0_begin("checkpoint", "checkpoint", label)
        p0_pause_t0 = p0_paused_t1 = None
        p0_create_t0 = p0_create_t1 = None
        p0_rp_t0 = p0_rp_t1 = None
        p0_dirty_t0 = p0_dirty_t1 = None
        p0_pf_t0 = p0_pf_t1 = None
        p0_cap_t0 = p0_cap_t1 = None
        p0_fsplit_t0 = p0_fsplit_t1 = None
        p0_present_t0 = p0_present_t1 = None
        p0_resume_t0 = p0_resumed_t1 = None
        p0_pub_t0 = p0_pub_t1 = None
        defer = False
        uffd = self.restore_mode != "file"
        # opt 1: in uffd mode mem_base is never None here (the prepare-time
        # baseline Full roots the chain), so every verb-path checkpoint is
        # a Diff into a FRESH mem path (FC merges a Diff into an existing
        # same-size file — reuse would corrupt) + an incremental split
        # against the newest memory manifest this process started from
        # (self.mem_base). File mode takes no baseline: the first
        # checkpoint on THIS VM process is Full (a parentless split).
        # Invariant: post-uffd-restore memory content == the parent
        # manifest exactly — untouched pages are holes and inherit the
        # parent's chunk hash; guest-written pages are dirty-tracked and
        # present in the Diff. FC's dirty tracking (KVM log / mincore) is
        # a superset of truly-dirty, so inheritance is content-correct.
        # Manifest v4 — the chain bound is a DENSE FLATTEN cadence, not a
        # parentless capture: a parentless live Full would read the lazy-
        # restored VM's mincore-absent pages as zero even where the parent
        # holds content. When the LANDED chain's depth reaches the cadence
        # (AGENTVFS_FC_FULL_EVERY, default 16) the next Diff still chains
        # against mem_base (same dirty bitmap, same inheritance) but the
        # split runs with AGENTVFS_MEM_SPARSE=0 in THAT process only,
        # emitting a self-contained dense v3 (absent pages inherit through
        # the resolved parent chain) — depth resets to 0 without ever
        # re-walking resident memory.
        full = self.mem_base is None or not uffd
        flatten = (not full and self.mem_base is not None
                   and self._full_every() > 0
                   and self.mem_depth >= self._full_every())
        live = self._live() and uffd
        pf = None   # p57: the pre-pause pairing preflight (knob-armed only)
        if self._block() and self._async_harvest():
            # p57 round-2 fix: the hazard-4 pairing check runs BEFORE the
            # pause — both facts it compares are pre-pause facts, and a
            # raise here leaves the VM running (never a paused-guest
            # strand). See _async_pairing_preflight for the three states.
            pf = self._async_pairing_preflight()
        m_mland = None   # --defer-land: a leftover capture's land retry
        if self.pending_mem_land is not None:
            # --defer-land: a leftover CAPTURED capture (a failed
            # post_verb land) resolves HERE, pre-pause — the boundary
            # force-land (the p57 land_retry analogue), never a silent
            # capture-over. A raise here leaves the VM RUNNING (the
            # p57-val2 never-strand rule); a lost land stays lost (the
            # lineage chains past it) and this capture proceeds.
            m_mland = self._force_land_mem("checkpoint-retry")
        # p98 hazard injection (debug knob AGENTVFS_DEBUG_CK_RM_HOLD_MS, fs
        # arm only): arm the daemon's rm-hold trigger, then pause only once a
        # removemapping reply is engaged-held — a deterministic
        # consumed-not-replied loss across the snapshot boundary.
        hold_ms = int(os.environ.get("AGENTVFS_DEBUG_CK_RM_HOLD_MS", "0"))
        if hold_ms and not self._block():
            tH = time.perf_counter()
            trig = self.sandbox / "rm-hold-arm"
            dlog = self.act / "nydusd.log"
            mark = dlog.stat().st_size if dlog.exists() else 0
            trig.write_text("1")
            engaged = False
            while time.time() - tH < 20:
                try:
                    with open(dlog, "rb") as f:
                        f.seek(mark)
                        engaged = b"RM-HOLD engaged" in f.read()
                except FileNotFoundError:
                    pass
                if engaged:
                    break
                time.sleep(0.05)
            if not engaged:
                trig.unlink(missing_ok=True)
                print("[p98] rm-hold never engaged within 20s — pausing "
                      "without the hazard", flush=True)
            else:
                print(f"[p98] rm-hold engaged after "
                      f"{(time.perf_counter() - tH) * 1e3:.0f}ms — pausing "
                      "into the held request", flush=True)
        p0_pause_t0 = self._phase0_begin("checkpoint", "pause_patch", label)
        t0 = time.perf_counter()
        self.fc("PATCH", "/vm", {"state": "Paused"})
        self.ckpt_paused = True   # the resume fence's window opens
        t1 = time.perf_counter()
        p0_paused_t1 = self._phase0_end("checkpoint", "pause_patch", label,
                                        p0_pause_t0)
        harvest = None
        block_root = None
        m_ah = None   # p57: the async-harvest capture fields (knob-armed only)
        if self._block():
            # Phase 25: harvest + commit the paused VM's upper BEFORE the
            # RAM snapshot (the state triple is taken at one paused instant:
            # upper copy, CAS root, RAM image). The verb's root is the
            # memsnap split's --fs-root.
            # p57 async harvest (AGENTVFS_FC_ASYNC_HARVEST=1): in-verb =
            # CAPTURE only (the durable freeze-point copy — 9-52 ms); the
            # parse/apply/serialize/write_ref land runs post-verb via
            # post_verb's /block/land (see _land_pending). The label is NOT
            # rollback-able until landed; the daemon force-lands at every
            # rollback/fork/branch_select/next-commit boundary under the
            # control mutex (see _force_land).
            if self._async_harvest():
                p0_blk = self._phase0_begin("checkpoint", "block_capture",
                                            label)
                tH = time.perf_counter()
                resp = json.loads(self.api(
                    "POST", "/api/v2/agentvfs/block/capture") or "{}")
                if not resp.get("seq") or resp.get("watermark") != "captured":
                    raise RuntimeError(f"async capture verb failed: {resp}")
                self.pending_land = label
                # the failed-land probe's disambiguator: a last_landed_seq
                # match after a transport-class land failure proves the
                # daemon completed THIS label's land (see _land_pending)
                self.pending_capture_seq = resp["seq"]
                m_ah = {"async_harvest": True, "watermark": "captured",
                        "capture_seq": resp["seq"],
                        "capture_ms": resp.get("copy_ms", 0),
                        "capture_us": int((time.perf_counter() - tH) * 1e6)}
                self._phase0_end("checkpoint", "block_capture", label, p0_blk)
                if pf["rebase"] is not None or pf["land_retry"] is not None:
                    # the pre-pause pairing preflight's visible outcome —
                    # the re-base (state b) and/or a leftover label's land
                    # retry, recorded, never silent
                    m_ah["pairing_preflight"] = {
                        k: v for k, v in pf.items() if v is not None}
            else:
                p0_blk = self._phase0_begin("checkpoint", "block_checkpoint",
                                            label)
                tH = time.perf_counter()
                resp = json.loads(self.api("POST", "/api/v2/agentvfs/checkpoint") or "{}")
                block_root = resp.get("root")
                if not block_root:
                    raise RuntimeError(f"block checkpoint verb failed: {resp}")
                harvest = resp.get("harvest") or {}
                harvest["verb_wall_ms"] = int((time.perf_counter() - tH) * 1e3)
                self._phase0_end("checkpoint", "block_checkpoint", label,
                                 p0_blk)
        # Leg-2/3 live mode: with the patched vendored FC, snapshot/create
        # runs WITHOUT mem_file_path (STATE-ONLY — the vmstate file is the
        # whole FC artifact; no memory file is written at all) and the
        # memory image is the in-pause memsnap --live split off the
        # brokered guest_mem memfd (must finish inside the pause for a
        # consistent image; p46: 845 ms). The vmstate still comes from FC
        # — it embeds DEVICE_STATE (the memory/fs pairing) and cannot be
        # read live. Stock mode keeps mem_file_path exactly as before.
        runtime_prepared = None
        create_body = {"snapshot_path": str(self.sandbox / f"snap-{label}.vmstate")}
        m_fadv = 0   # p51: set by the live arm after resume (see _live_fadv)
        m_rewarm = 0  # p52: set by the live BLOCK arm (see _live_rewarm)
        m_pf = None   # p56: set by the live arm IN-pause (see _prefault_live)
        if live:
            # state-only: snapshot_type's memory implication is ignored by
            # the patch (kept for API shape); no mem_file_path at all.
            create_body["snapshot_type"] = "Diff"
        else:
            create_body["snapshot_type"] = "Full" if full else "Diff"
            create_body["mem_file_path"] = str(self.sandbox / f"snap-{label}.mem")
        p0_create_t0 = self._phase0_begin("checkpoint", "snapshot_create",
                                          label)
        resp_create = self.fc("PUT", "/snapshot/create", create_body)
        p0_create_t1 = self._phase0_end("checkpoint", "snapshot_create", label,
                                        p0_create_t0)
        if live and resp_create.strip():
            # the patched FC returns an empty body on success (204); a body
            # means an error — almost certainly an UNPATCHED FC rejecting
            # the missing mem_file_path. Die loudly, never fall back.
            raise RuntimeError(
                f"live checkpoint: state-only snapshot/create failed "
                f"(is the vendored FC rebuilt at the state-only-snapshot "
                f"commit a6d4e8f7? cargo build in thirdparty/firecracker): "
                f"{resp_create[:300]}")
        if not self._block():
            # DEVICE_STATE save advances the branch inside snapshot/create.
            # Prepare at this same paused instant so expected_old names that commit.
            p0_rp_t0 = self._phase0_begin("checkpoint", "runtime_prepare",
                                          label)
            runtime_prepared = self._runtime_prepare()
            p0_rp_t1 = self._phase0_end("checkpoint", "runtime_prepare", label,
                                        p0_rp_t0)
        t_snap = (time.perf_counter() - t1) * 1e6
        # TRACK (AGENTVFS_FC_TRACK=1): the true-dirty contract — a live Diff
        # split takes its present set from KVM's own dirty log instead of
        # the mincore census. Fetch-and-clear on the FC API socket (the same
        # curl channel snapshot/create uses), saved host-side and passed to
        # memsnap as --dirty-bitmap. The first Diff after (re)boot fetches
        # everything dirtied since boot ⊇ dirt-since-parent. Loud on ANY
        # error: the knob explicitly asked for the contract, so a silent
        # mincore fallback would defeat the A/B. TRACK off: this branch is
        # never entered (byte-for-byte today's behavior).
        # MEASURED CAVEAT (2026-08-25): the KVM log sees only vCPU writes —
        # host-side writers into guest RAM (nydusd DAX fills, vring
        # updates) are invisible to it, so the dirty-restricted split
        # restores stale pages and the reset shape wedges at its first
        # post-restore virtio-fs op (see the module note above). Sound for
        # linear (never-restoring) lineages only until a host-writer dirty
        # source is unioned in.
        dirty_path = None
        dirty_pages = None
        t_dirty_us = 0
        if live and not full and self._track_dirty():
            p0_dirty_t0 = self._phase0_begin("checkpoint", "dirty_fetch",
                                             label)
            tD = time.perf_counter()
            r = subprocess.run(
                ["curl", "-sS", "-f", "--unix-socket",
                 str(self.act / "fc.sock"),
                 f"http://localhost/vm/guest-dirty-log"],
                capture_output=True, text=True, check=False)
            if r.returncode != 0 or not r.stdout.strip():
                raise RuntimeError(
                    f"TRACK: GET /vm/guest-dirty-log failed (rc={r.returncode}): "
                    f"{(r.stderr or r.stdout).strip()[:300]} — the dirty-bitmap "
                    "contract needs the vendored FC rebuilt (GET /vm/guest-dirty-"
                    "log) and machine-config track_dirty_pages=true")
            try:
                dlog = json.loads(r.stdout)
                dirty_pages = sum(
                    bin(int(s["bitmap_hex"][i:i + 16], 16)).count("1")
                    for s in dlog["slots"]
                    for i in range(0, len(s["bitmap_hex"]), 16))
            except (KeyError, TypeError, ValueError) as e:
                raise RuntimeError(
                    f"TRACK: malformed guest-dirty-log body: {e}") from e
            dirty_path = self.act / f"dirty-{label}.json"
            dirty_path.write_text(r.stdout)
            t_dirty_us = int((time.perf_counter() - tD) * 1e6)
            p0_dirty_t1 = self._phase0_end("checkpoint", "dirty_fetch", label,
                                           p0_dirty_t0)
        self.ckpt_seq = getattr(self, "ckpt_seq", {})
        self.ckpt_seq[label] = seq
        self.last_ckpt = label
        # fs root comes from the prepared runtime tree. The block arm keeps
        # its existing checkpoint/land pairing protocol.
        if runtime_prepared is not None:
            fs_root = runtime_prepared["tree"]
        else:
            fs_root = sh_out([STORE_DUMP, str(self._store()), "--branch", self._branch(), "--list"])
            fs_root = re.sub(r"^branch=\S+ root=", "", fs_root.splitlines()[0])
        # p57 async harvest (spec Q1, option a): the only root at split time
        # is the PRIOR committed root — the verb's own root exists only at
        # land. The manifest's fs_root is pairing metadata (grep found no
        # restore-path consumer); the pairing/watermark proof itself moved
        # PRE-PAUSE (_async_pairing_preflight, the p57-val2 fix) — the
        # store ref and the tracker are both pre-pause facts, and the
        # internal commit re-derives the standing ref idempotently (pinned
        # in block.rs), so raising mid-pause bought nothing but strand risk.
        # The knob-off arm's verb-root == store-ref check stays here.
        if block_root is not None and block_root != fs_root:
            raise RuntimeError(
                f"block checkpoint: verb root {block_root} != store ref {fs_root}")
        # capture_depth: the depth this split's manifest carries. full /
        # flatten and a globally-disabled sparse knob all emit self-
        # contained dense v3 (depth 0); a sparse Diff is its parent's depth
        # + 1. Computed at CAPTURE so a successful land promotes WITHOUT
        # spawning a manifest-head probe (only restore/rollback/fork —
        # history manifests — pay that query, see _mem_depth_promote).
        capture_depth = 0 if (full or flatten
                              or not self._sparse_enabled()) \
            else self.mem_depth + 1
        # The flatten cadence's knob: a dense flatten runs THIS split with
        # AGENTVFS_MEM_SPARSE=0 in the SPLIT PROCESS ONLY (per-invocation
        # env — never the adapter's global environment; memsnap reads the
        # knob at each split entry).
        split_env = None
        if flatten:
            split_env = dict(os.environ)
            split_env["AGENTVFS_MEM_SPARSE"] = "0"
        if live:
            # the split runs while Paused: mem_base inheritance, the
            # manifest commit, and the present-page census all see the
            # same frozen instant the snapshot saw.
            p0_memfd_t0 = self._phase0_begin("checkpoint", "live_memfd",
                                             label)
            memfd = self._live_memfd()
            self._phase0_end("checkpoint", "live_memfd", label, p0_memfd_t0)
            try:
                if self._live_prefault() and not full:
                    # p56: pre-fault the safe absent set BEFORE the split —
                    # the split's own walk_live_pages mincore is then the
                    # re-walk (faulted pages hash fresh; the swapped page is
                    # gone). Parentless fulls skip: no parent manifest → no
                    # inheritance → no staleness to fix (see _prefault_live).
                    p0_pf_t0 = self._phase0_begin("checkpoint", "prefault",
                                                  label)
                    m_pf = self._prefault_live(memfd, label)
                    p0_pf_t1 = self._phase0_end(
                        "checkpoint", "prefault", label, p0_pf_t0,
                        prefault_skipped=m_pf.get("prefault_skipped"))
                    if m_pf["prefault_skipped"] is not None:
                        # fail-closed (p56-val): a skipped prefault means a
                        # re-dirtied page can still be out of RAM — the
                        # split would hand its absent slot the parent's
                        # STALE chunk bytes (the p49 STALE-PROVEN class).
                        # Die IN the pause, before the split; at_verb's
                        # resume fence returns the guest to Resumed and the
                        # failed verb row carries the reason. Only the
                        # proven-safe abstention (swap-clean) or an armed-
                        # and-faulted plan reaches the split.
                        raise RuntimeError(
                            "live prefault skipped — refusing the split "
                            f"(fail-closed, stale-inherit class): "
                            f"{m_pf['prefault_skipped']}")
                p0_cap_t0 = self._phase0_begin("checkpoint", "capture_split",
                                               label)
                t2 = time.perf_counter()
                split_cmd = [MEMSNAP, "split", "--firecracker",
                             "--live", "--pid", str(self.fc_proc.pid),
                             "--memfd-fd", str(memfd),
                             "--mem-size",
                             str(self._machine_cfg()["mem_size_mib"]
                                 * 1024 * 1024),
                             "--vmstate", str(self.sandbox / f"snap-{label}.vmstate"),
                             "--store", str(self._store()),
                             "--fs-root", fs_root]
                if not full:
                    split_cmd += ["--incremental",
                                  "--parent-manifest", self.mem_base]
                    if dirty_path is not None:
                        # the contract's present set: the fetch-and-clear
                        # bitmap taken above, in the same pause
                        split_cmd += ["--dirty-bitmap", str(dirty_path)]
                defer = self._async_land() and not full
                if defer:
                    # --defer-land: the capture mutates the store NOT AT
                    # ALL (memsnap rejects --defer-land without --live
                    # --incremental, hence the not-full gate). A flatten
                    # Diff defers like any other (it still chains against
                    # mem_base; only the emitted format is dense).
                    split_cmd += ["--defer-land"]
                # loud on failure (sh_out would return "" silently): a
                # failed live split must abort the checkpoint, never hand
                # an empty manifest to mem_base.
                if defer:
                    # the two-phase split: stdout line 1 `captured
                    # <mhash>` is printed the moment the capture is
                    # complete and guest-independent (the mappings are
                    # dropped — the VM may resume); the proc then blocks
                    # on stdin for the land trigger (post_verb's `land`
                    # line / EOF — see _land_pending_mem). EOF or death
                    # BEFORE the captured line = capture failure:
                    # kill/reap and abort exactly like the sync raise.
                    proc = subprocess.Popen(
                        split_cmd, stdin=subprocess.PIPE,
                        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                        text=True, pass_fds=(memfd,), env=split_env)
                    line = proc.stdout.readline()
                    t_split = (time.perf_counter() - t2) * 1e6
                    p0_cap_t1 = self._phase0_end(
                        "checkpoint", "capture_split", label, p0_cap_t0,
                        defer=True)
                    if not line.startswith("captured "):
                        proc.kill()
                        err = proc.stderr.read()
                        proc.wait()
                        self._phase0_save_stderr(f"split-{label}", err)
                        raise RuntimeError(
                            f"live memsnap split failed "
                            f"(rc={proc.returncode}): {err.strip()[:500]}")
                    manifest = line[len("captured "):].strip()
                    # the mhash is final at capture, but the lineage
                    # promotes ONLY at LANDED (see _land_pending_mem); the
                    # capture-time depth rides the tracker so the land
                    # promotes without a manifest-head spawn
                    self.pending_mem_land = (label, manifest, proc, capture_depth, runtime_prepared)
                else:
                    r = subprocess.run(split_cmd, pass_fds=(memfd,),
                                       capture_output=True, text=True,
                                       check=False, env=split_env)
                    t_split = (time.perf_counter() - t2) * 1e6
                    p0_cap_t1 = self._phase0_end(
                        "checkpoint", "capture_split", label, p0_cap_t0,
                        defer=False, returncode=r.returncode)
                    self._phase0_save_stderr(f"split-{label}", r.stderr)
                    if r.returncode != 0 or not r.stdout.strip():
                        raise RuntimeError(
                            f"live memsnap split failed (rc={r.returncode}): "
                            f"{r.stderr.strip()[:500]}")
                    manifest = r.stdout
                p0_present_t0 = self._phase0_begin("checkpoint",
                                                   "present_census", label)
                present_pages = self._live_present_pages(
                    memfd, self._machine_cfg()["mem_size_mib"] * 1024 * 1024)
                p0_present_t1 = self._phase0_end(
                    "checkpoint", "present_census", label, p0_present_t0,
                    present_pages=present_pages)
            finally:
                os.close(memfd)
            p0_resume_t0 = self._phase0_begin("checkpoint", "resume_patch",
                                              label)
            self.fc("PATCH", "/vm", {"state": "Resumed"})
            self.ckpt_paused = False   # the fence's window closes (success)
            p0_resumed_t1 = self._phase0_end("checkpoint", "resume_patch",
                                             label, p0_resume_t0)
            if self.pending_mem_land is not None \
                    and self.pending_mem_land[0] == label \
                    and self._land_at_resume():
                # p109: the capture is guest-independent — start the land
                # the moment the guest resumes; the resume→GO window is
                # free overlap. _land_pending_mem collects (and promotes)
                # at post_verb as before.
                self._trigger_land_mem()
            diff_pages = None if full else present_pages
            if self._live_fadv():
                # p51: drop the just-appended store bytes from the page
                # cache (see _live_fadv) — AFTER resume, off the pause.
                m_fadv = self._fadvise_store()
            if self._block() and self._live_rewarm():
                # p52: flush the dirty-writeback queue the live split just
                # loaded (see _live_rewarm) — off the pause, so the next
                # rollback's harvest store-appends don't ride it.
                m_rewarm = self._rewarm_store()
        else:
            mem = self.sandbox / f"snap-{label}.mem"
            diff_pages = self._sparse_pages(mem) if not full else None
            p0_fsplit_t0 = self._phase0_begin("checkpoint", "file_split",
                                              label)
            t2 = time.perf_counter()
            split_cmd = [MEMSNAP, "split", "--firecracker",
                         "--mem-file", str(mem),
                         "--vmstate", str(self.sandbox / f"snap-{label}.vmstate"),
                         "--store", str(self._store()),
                         "--fs-root", fs_root]
            if not full:
                split_cmd += ["--incremental", "--parent-manifest", self.mem_base]
            if phase0_enabled():
                r = subprocess.run(split_cmd, capture_output=True, text=True,
                                   env=split_env)
                manifest = r.stdout.strip()
                t_split = (time.perf_counter() - t2) * 1e6
                p0_fsplit_t1 = self._phase0_end(
                    "checkpoint", "file_split", label, p0_fsplit_t0,
                    returncode=r.returncode)
                self._phase0_save_stderr(f"split-{label}", r.stderr)
            else:
                manifest = sh_out(split_cmd, env=split_env)
                t_split = (time.perf_counter() - t2) * 1e6
                p0_fsplit_t1 = self._phase0_end(
                    "checkpoint", "file_split", label, p0_fsplit_t0)
            p0_resume_t0 = self._phase0_begin("checkpoint", "resume_patch",
                                              label)
            self.fc("PATCH", "/vm", {"state": "Resumed"})
            self.ckpt_paused = False   # the fence's window closes (success)
            p0_resumed_t1 = self._phase0_end("checkpoint", "resume_patch",
                                             label, p0_resume_t0)
        self._phase0_pause_window(
            label, p0_pause_t0, p0_paused_t1, p0_resume_t0, p0_resumed_t1,
            {
                "pause_patch_us": self._phase0_us(p0_pause_t0, p0_paused_t1),
                "snapshot_create_us": self._phase0_us(p0_create_t0,
                                                      p0_create_t1),
                "runtime_prepare_us": self._phase0_us(p0_rp_t0, p0_rp_t1),
                "dirty_fetch_us": self._phase0_us(p0_dirty_t0, p0_dirty_t1),
                "prefault_us": self._phase0_us(p0_pf_t0, p0_pf_t1),
                "capture_split_us": self._phase0_us(p0_cap_t0, p0_cap_t1),
                "file_split_us": self._phase0_us(p0_fsplit_t0, p0_fsplit_t1),
                "present_census_us": self._phase0_us(p0_present_t0,
                                                     p0_present_t1),
                "resume_patch_us": self._phase0_us(p0_resume_t0,
                                                   p0_resumed_t1),
            },
            ts=p0_resumed_t1)
        if runtime_prepared is not None and self.pending_mem_land is None:
            p0_pub_t0 = self._phase0_begin("checkpoint", "runtime_publish",
                                           label)
            self._runtime_publish(runtime_prepared, manifest.strip())
            p0_pub_t1 = self._phase0_end("checkpoint", "runtime_publish",
                                         label, p0_pub_t0)
        if self.pending_mem_land is not None \
                and self.pending_mem_land[0] == label:
            # --defer-land: the fs root committed at the DEVICE_STATE
            # save and the vmstate is FC's artifact — both durable now.
            # ckpt_manifest/mem_base promote ONLY at LANDED (post_verb's
            # _land_pending_mem): the mhash is final at capture, but the
            # store objects exist only after the land — a failed land
            # leaves the lineage at the previous manifest (and its depth).
            self.ckpt_root[label] = fs_root
            self.ckpt_snap[label] = self.sandbox / f"snap-{label}.vmstate"
        elif self.pending_land == label:
            # p57: the label is CAPTURED, not LANDED — ckpt_root (the
            # rollback target) stays at the PRIOR landed checkpoint's value
            # until the land completes (post_verb promotes it). The RAM
            # half (ckpt_snap/ckpt_manifest/mem_base) lands now: it is
            # durable and immutable the moment the split commits. The
            # depth rides capture_depth — full/flatten/knob-off are 0, a
            # sparse Diff is parent+1, exactly what the split encoded.
            self.ckpt_snap[label] = self.sandbox / f"snap-{label}.vmstate"
            self.ckpt_manifest[label] = manifest.strip()
            self.mem_base = manifest.strip()   # newest memory state on this VM
            self.mem_depth = capture_depth
        else:
            self.ckpt_root[label] = fs_root
            self.ckpt_snap[label] = self.sandbox / f"snap-{label}.vmstate"
            self.ckpt_manifest[label] = manifest.strip()
            self.mem_base = manifest.strip()   # newest memory state on this VM
            self.mem_depth = capture_depth
        if uffd and not live:
            # opt 3: the raw mem file is redundant once the split lands
            # (rollback/fork ride the memserve path); kept in file mode.
            # (live mode writes no mem file at all)
            mem.unlink(missing_ok=True)
        p0_du_t0 = self._phase0_begin("checkpoint", "store_du", label)
        store_bytes = int(sh_out(["du", "-sb", str(self._store())]).split()[0])
        p0_du_t1 = self._phase0_end("checkpoint", "store_du", label,
                                    p0_du_t0)
        m = {
            "verb": "checkpoint", "label": label,
            # metric fields (perop.csv carries latency_us; the A/B compares
            # pause-window totals and verb walls): file mode — latency_us
            # = the FC create call, dump_us = the post-verb split, fs_us =
            # the pause; live mode — latency_us covers the FULL pause
            # window (create + live split, which must stay inside it),
            # live_hash_us = the live split alone, dump_us = 0 (there is
            # no post-verb dump leg), fs_us = the pause as before.
            # --defer-land: the in-pause "split" is the capture only —
            # the land wall rides mem_land_us, off the pause.
            # p56: the pre-fault leg runs inside the pause (between create
            # and the split) — its cost belongs in the window. TRACK: the
            # guest-dirty-log fetch likewise runs inside the window.
            "latency_us": int(t_snap + (t_split
                                        + (m_pf["prefault_us"] if m_pf else 0)
                                        + t_dirty_us
                                        if live else 0)),
            "dump_us": 0 if live else int(t_split),
            "fs_us": int((t1 - t0) * 1e6),
            "snap_type": "Full" if full else "Diff",
            "live": live,
            # manifest v4: the standing lineage depth at record time (a
            # --defer-land capture promotes at LANDED, post_verb), and the
            # depth the capture itself carries (full/flatten/knob-off 0,
            # sparse Diff parent+1) — the land applies it as mem_depth.
            # mem_flatten marks a dense-full-manifest flatten: a Diff
            # against mem_base, split knob-off in-process, whose
            # self-contained v3 cuts the chain and resets the depth.
            "mem_depth": self.mem_depth,
            "mem_capture_depth": capture_depth,
            "mem_flatten": flatten,
            "fadv_dropped": m_fadv,
            "rewarm_us": m_rewarm,
            "diff_pages": diff_pages,
            "status": "ok", "fs_root": fs_root, "manifest": manifest.strip(),
            "store_bytes_delta": store_bytes,
        }
        if live:
            m["live_hash_us"] = int(t_split)
            m["present_pages"] = present_pages
            if defer:
                # --defer-land: live_hash_us is the CAPTURE wall (to the
                # `captured` line); the land's fields (mem_land_us, the
                # landed watermark, mem_land_reason/mem_land_error) are
                # stamped by post_verb AFTER the guest resumes.
                m["mem_watermark"] = "captured"
            if dirty_pages is not None:
                # TRACK: the contract's present set — bits set in the
                # fetch-and-clear log, next to the mincore census for the
                # A/B (the split hashed exactly these pages)
                m["dirty_pages"] = dirty_pages
                m["dirty_fetch_us"] = t_dirty_us
            if m_pf is not None:
                # p56: the pre-fault leg's fields — present only when the
                # leg ran (=0 opts out entirely, so legacy opt-out records
                # stay byte-identical)
                m.update(m_pf)
        if m_ah is not None:
            # p57: the async-harvest watermark fields — knob-armed records
            # only (default-off records stay byte-identical). The land
            # metrics (land_us/land_root/watermark=landed) are stamped by
            # post_verb AFTER the guest resumes.
            m.update(m_ah)
        if m_mland is not None:
            # --defer-land: the leftover capture's pre-pause land retry
            # rides nested (the p57 land_retry analogue — never silent);
            # this verb's own top-level mem_* fields are unaffected
            m["mem_land_retry"] = m_mland
        if harvest is not None:
            m["harvest"] = harvest
        self._phase0_end("checkpoint", "checkpoint", label, p0_ckpt,
                         status=m["status"], snap_type=m["snap_type"],
                         live=live, full=full, flatten=flatten,
                         latency_us=m["latency_us"], defer=bool(defer),
                         pending_mem_land=bool(
                             self.pending_mem_land is not None
                             and self.pending_mem_land[0] == label))
        return m

    def _checkpoint_fs_only(self, label, seq):
        """Phase 32: a RAM-free checkpoint for a pure-inplace lineage — the
        fs commit only, no RAM snapshot/split. Both arms commit through the
        daemon checkpoint verb (arm-agnostic; the block arm harvests the
        paused upper first, the fs arm flushes staged data then commits) —
        the fs arm's normal checkpoint rides the snapshot's DEVICE_STATE, so
        a RAM-free fs checkpoint must use the explicit verb instead. The
        state triple collapses to the CAS root: no ckpt_snap/ckpt_manifest,
        and mem_base stays at the last RAM-bearing manifest (the baseline),
        so a later RAM-bearing Diff checkpoint's inheritance is undisturbed.
        """
        p0_ckpt = self._phase0_begin("checkpoint", "checkpoint", label)
        p0_pause_t0 = self._phase0_begin("checkpoint", "pause_patch", label)
        t0 = time.perf_counter()
        self.fc("PATCH", "/vm", {"state": "Paused"})
        self.ckpt_paused = True   # the resume fence's window opens
        t1 = time.perf_counter()
        p0_paused_t1 = self._phase0_end("checkpoint", "pause_patch", label,
                                        p0_pause_t0)
        p0_api_t0 = self._phase0_begin("checkpoint", "fs_checkpoint", label)
        resp = json.loads(self.api("POST", "/api/v2/agentvfs/checkpoint") or "{}")
        p0_api_t1 = self._phase0_end("checkpoint", "fs_checkpoint", label,
                                     p0_api_t0)
        fs_root = resp.get("root")
        if not fs_root:
            raise RuntimeError(f"fs-only checkpoint verb failed: {resp}")
        harvest = resp.get("harvest")
        p0_resume_t0 = self._phase0_begin("checkpoint", "resume_patch", label)
        self.fc("PATCH", "/vm", {"state": "Resumed"})
        self.ckpt_paused = False   # the fence's window closes (success)
        p0_resumed_t1 = self._phase0_end("checkpoint", "resume_patch", label,
                                         p0_resume_t0)
        self._phase0_pause_window(
            label, p0_pause_t0, p0_paused_t1, p0_resume_t0, p0_resumed_t1,
            {
                "pause_patch_us": self._phase0_us(p0_pause_t0, p0_paused_t1),
                "fs_checkpoint_us": self._phase0_us(p0_api_t0, p0_api_t1),
                "resume_patch_us": self._phase0_us(p0_resume_t0,
                                                   p0_resumed_t1),
            },
            ts=p0_resumed_t1)
        self.ckpt_seq = getattr(self, "ckpt_seq", {})
        self.ckpt_seq[label] = seq
        self.last_ckpt = label
        self.ckpt_root[label] = fs_root
        p0_du_t0 = self._phase0_begin("checkpoint", "store_du", label)
        store_bytes = int(sh_out(["du", "-sb", str(self._store())]).split()[0])
        p0_du_t1 = self._phase0_end("checkpoint", "store_du", label, p0_du_t0)
        m = {
            "verb": "checkpoint", "label": label,
            # the RAM-free wall is the pause + the fs-commit verb (no
            # snapshot/create, no split): latency_us is the verb wall.
            "latency_us": int((time.perf_counter() - t1) * 1e6),
            "fs_us": int((t1 - t0) * 1e6),
            "dump_us": 0, "snap_type": "fs-only", "diff_pages": None,
            "status": "ok", "fs_root": fs_root, "ram_free": True,
            "store_bytes_delta": store_bytes,
        }
        if harvest is not None:
            m["harvest"] = harvest
        self._phase0_end("checkpoint", "checkpoint", label, p0_ckpt,
                         status="ok", snap_type="fs-only", ram_free=True,
                         latency_us=m["latency_us"])
        return m

    def _rollback(self, label, extra):
        if self.restore_mode == "file":
            return self._rollback_file(label, extra)
        if self._rollback_inplace_enabled():
            return self._rollback_inplace(label, extra)
        if label not in self.ckpt_snap:
            raise RuntimeError(
                f"checkpoint {label} is RAM-free (AGENTVFS_FC_CKPT=fs): only "
                "in-place rollback can target it (no RAM image to restore)")
        if self.pending_land:
            # p57: the label must be LANDED before the restore envelope
            # consumes its triple (this also promotes ckpt_root[label], so
            # the target read below sees it: rebound upper + rolled-back
            # CAS).
            self._force_land("rollback-restore")
        if self.pending_mem_land is not None:
            # --defer-land: the restore envelope serves the target's
            # manifest FROM THE STORE — a pending capture's land must
            # complete first (promotes ckpt_manifest/mem_base; a lost
            # land fails loudly at the manifest guard below).
            self._force_land_mem("rollback-restore")
        if label not in self.ckpt_root:
            # p57: a vanished CAPTURED label (see _land_pending's
            # land_state) — fail loudly at the verb fence; the failed row
            # still gets its GO (respond's never-strand fence).
            raise RuntimeError(
                f"rollback target {label} has no landed root (the label "
                "never landed, or its capture vanished in a failed land — "
                "see the checkpoint record's land_state)")
        if label not in self.ckpt_manifest:
            # --defer-land: the label's mem land was lost (see the
            # checkpoint record's mem_land_error) — the restore envelope
            # has no manifest to serve; fail loudly pre-kill (the lineage
            # stayed at the parent manifest).
            raise RuntimeError(
                f"rollback target {label} has no landed memory manifest "
                "(its --defer-land land failed — see the checkpoint "
                "record's mem_land_error)")
        root = self.ckpt_root[label]
        vmstate = self.ckpt_snap[label]
        manifest = self.ckpt_manifest[label]
        p0_rb = self._phase0_begin("rollback", "rollback", label)
        p0_fs_t0 = self._phase0_begin("rollback", "fs_rollback_api", label)
        t0 = time.perf_counter()
        resp = self.api("POST", "/api/v2/agentvfs/rollback", {"root": root})
        t_fs = (time.perf_counter() - t0) * 1e6
        self._phase0_end("rollback", "fs_rollback_api", label, p0_fs_t0)
        # p57: the rollback verb heads the branch ref at the TARGET root
        # (swap_tree's write_ref) — re-base the pairing tracker eagerly so
        # the next armed checkpoint's pre-flight check expects it (a
        # rollback to c_k makes the ref c_k's root by construction).
        self.landed_root = root
        p0_kill_t0 = self._phase0_begin("rollback", "kill_active", label)
        t1 = time.perf_counter()
        self._kill_active()
        self._phase0_end("rollback", "kill_active", label, p0_kill_t0)
        p0_pool_t0 = self._phase0_begin("rollback", "pool_claim", label)
        entry = self._pool_claim()
        self._phase0_end("rollback", "pool_claim", label, p0_pool_t0)
        if self.fifo_fd is not None:
            os.close(self.fifo_fd)
        self.act = entry["dir"]
        self.fc_proc = entry["fc"]
        self.fifo_fd = entry["fifo_fd"]
        p0_serve_t0 = self._phase0_begin("rollback", "serve_claim", label)
        tS = time.perf_counter()
        sdir, self.serve_proc, serve_pooled = self._serve_claim(manifest)
        t_serve = (time.perf_counter() - tS) * 1e6
        self._phase0_end("rollback", "serve_claim", label, p0_serve_t0,
                         serve_pooled=serve_pooled)
        # the daemon spawns only now: sole RW owner of the shared store,
        # so its open-time recovery can only discard the dead lineage's
        # unfsynced tail — which is precisely the rollback's job
        p0_cfg_t0 = self._phase0_begin("rollback", "cfg_write", label)
        self._write_cfg(self.act)
        self._phase0_end("rollback", "cfg_write", label, p0_cfg_t0)
        p0_nyd_t0 = self._phase0_begin("rollback", "nydusd", label)
        self.nydusd_proc = self._start_nydusd(self.act,
                                                sdir / "serve-backend.sock")
        self._phase0_end("rollback", "nydusd", label, p0_nyd_t0)
        # pin the fs ref explicitly (don't rely on the killed daemon's
        # rollback write having fsynced before its recovery)
        p0_pin_t0 = self._phase0_begin("rollback", "pin_rollback_api", label)
        resp2 = self.api("POST", "/api/v2/agentvfs/rollback", {"root": root})
        t_claim = (time.perf_counter() - t1) * 1e6
        self._phase0_end("rollback", "pin_rollback_api", label, p0_pin_t0)
        block_rebind = None
        if self._block():
            # Phase 25: restore the state triple's upper leg — a fresh
            # sparse copy of the checkpoint's upper (vda stays at the
            # lineage's birth image: the physical-stability rule).
            p0_br_t0 = self._phase0_begin("rollback", "block_rebind", label)
            block_rebind = self._block_rebind_upper(
                root, extra.get("restore_paths", ()))
            self._phase0_end("rollback", "block_rebind", label, p0_br_t0)
        p0_load_t0 = self._phase0_begin("rollback", "snapshot_load", label)
        t3 = time.perf_counter()
        # TRACK: carry dirty tracking across the restore — FC's load body
        # honors track_dirty_pages (the restored VM's guest memory is
        # created with KVM bitmaps and the fs device re-arms its LOG_SHMFD
        # log at activate). Without it the next TRACK checkpoint's GET
        # /vm/guest-dirty-log fails loudly (tracking off on the restored
        # process — it never ran the boot-time machine-config PUT).
        load_body = {
            "snapshot_path": str(vmstate),
            "mem_backend": {"backend_path": str(sdir / "serve.sock"),
                            "backend_type": "Uffd"},
            "resume_vm": True}
        if self._track_dirty():
            load_body["track_dirty_pages"] = True
        load_resp = self.fc("PUT", "/snapshot/load", load_body)
        t_load = (time.perf_counter() - t3) * 1e6
        self._phase0_end("rollback", "snapshot_load", label, p0_load_t0)
        resume = extra.get("resume_step")
        # the restored driver is parked at the CHECKPOINT's wait (snapshot
        # state), not the rollback verb's — respond to the checkpoint's seq
        seq_k = self.ckpt_seq[label]
        self._restore_n = getattr(self, "_restore_n", 0) + 1
        p0_go_t0 = self._phase0_begin("rollback", "go_write", label)
        os.write(self.fifo_fd,
                 f"GO {seq_k} {resume if resume is not None else '-'}"
                 f" lin:restore{self._restore_n}\n".encode())
        self._phase0_end("rollback", "go_write", label, p0_go_t0)
        # the claimed VM process started from this manifest — the next
        # checkpoint's incremental split inherits against it (and its
        # depth: the restored label may sit anywhere in the chain, so the
        # real manifest head decides, never a checkpoint count)
        self.mem_base = manifest
        p0_md_t0 = self._phase0_begin("rollback", "mem_depth_promote",
                                      label)
        self._mem_depth_promote(manifest)
        self._phase0_end("rollback", "mem_depth_promote", label, p0_md_t0)
        m = {
            "verb": "rollback", "label": label,
            "latency_us": int((time.perf_counter() - t0) * 1e6),
            "fs_us": int(t_fs), "respawn_us": int(t_claim),
            "serve_us": int(t_serve), "serve_pooled": serve_pooled,
            "load_us": int(t_load),
            "status": "ok", "rollback_resp": resp[:100], "pool_resp": resp2[:100],
            "load_resp": load_resp[:200],
            "store_bytes_delta": 0, "rss_bytes_delta": 0,
        }
        if block_rebind is not None:
            m["block_rebind"] = block_rebind
        self._phase0_end("rollback", "rollback", label, p0_rb,
                         status=m["status"], latency_us=m["latency_us"],
                         serve_pooled=serve_pooled)
        return m

    def _rollback_inplace_enabled(self):
        """Phase 30: AGENTVFS_FC_ROLLBACK=inplace — fs time-travel with
        process continuity instead of the VM restore envelope. Phase 37:
        the BLOCK arm's DEFAULT (§4z: in-place 279–407 ms, at/under the
        restore envelope's 271 ms floor before the restore's RAM scaling,
        and process continuity on top) — AGENTVFS_FC_ROLLBACK=restore
        prices the restore path. p122: the FS arm flips too — the drained
        in-place flow (asfsdrain sweep+sync, no FC pause) runs the reset
        dig's rollbacks at 71–83 ms vs restore's 275–394 ms, with the p40
        resurrection class closed by construction; the gate-B red that held
        the flip traced to the replay driver's EOF-wait envelope (a
        `nohup srv &` step's live server holds the pipe past the shell's
        exit), fixed driver-side — not an in-place correctness issue."""
        v = os.environ.get("AGENTVFS_FC_ROLLBACK")
        if v:
            return v == "inplace"
        return True

    def _rollback_inplace(self, label, extra):
        """In-place rollback: the VM keeps running. On the fs arm with the
        p122 drain armed (default): the guest driver quiesces the workload
        (SIGSTOP sweep + all-T wait + dead-man watchdog) and syncs BEFORE
        the swap — every guest-dirty byte lands in the old tree, so the
        p40 resurrection class is closed by construction (the witness
        stays, as evidence); no FC pause. Undrained (AGENTVFS_FC_RBDRAIN=0):
        the pre-p122 posture — pause, swap, resume, witness-only. On the
        block arm: pause, tail pre-capture, swap, resume, then the driver
        replays the delta pack through its own overlay. CAS rollback
        carries include_delta (the verb computes the replay manifest in
        memory AND — block arm only, include_rb_pack — assembles the
        rollback pack: every changed file's content in one synthetic
        side-plane file the guest reads as a single streamed read; the fs
        arm has no pack consumer, so it skips the assembly). Probe fds and
        the driver's process state ride through (the Gate-5 envelope the
        probe code was written for). The timing endpoint is the driver's
        RBAPPLIED marker on the block arm, the GO write on the fs arm. The
        verb's open-fd witness (Phase 40) rides the returned record —
        open_rewound/open_rewound_n in verbs-detail.jsonl."""
        seq = extra["seq"]
        forced = None   # p57: the force-land fields, merged into the record
        if self._block() and self.pending_land:
            # p57: a CAPTURED label is not rollback-able — force-land it
            # BEFORE the pause (pure host-side CAS work: the capture is an
            # already-frozen copy; the pause below exists for the TAIL
            # pre-capture + the swap). This also promotes the label's
            # ckpt_root entry, or classifies it (landed-by-daemon /
            # vanished — see _land_pending), so the guard below decides
            # with the truth in hand and a raise leaves the VM RUNNING
            # (the p57-val3 never-strand lesson). The daemon's control
            # mutex force-lands too; the adapter-side land keeps the label
            # bookkeeping and metrics truthful. Healthy runs never take
            # this branch (post_verb lands complete first), so rollback
            # walls are unchanged.
            forced = self._force_land("rollback-inplace")
        if self.pending_mem_land is not None:
            # --defer-land: land any pending capture BEFORE the pause
            # (pure host-side store work). The fs-arm in-place rollback
            # itself needs only the CAS root — durable since the
            # capture's DEVICE_STATE commit — so a lost mem land does
            # not block it; the boundary still resolves the tracker.
            self._force_land_mem("rollback-inplace")
        if label not in self.ckpt_root:
            # p57: a rollback target whose root never landed (a vanished
            # CAPTURED label — see _land_pending's land_state) fails HERE,
            # pre-pause: never a KeyError with the VM paused (strand). A
            # PENDING label does not trip this — the force-land above just
            # promoted it (or classified it; the classify-and-vanish case
            # lands here).
            raise RuntimeError(
                f"rollback target {label} has no landed root (the label "
                "never landed, or its capture vanished in a failed land — "
                "see the checkpoint record's land_state)")
        # p122: the fs arm's drained path replaces the VM pause with the
        # guest-side quiesce (SIGSTOP sweep + sync, acked before the swap).
        # The pause's p41 anomaly exposure leaves the rollback path with
        # it; the drain's dead-man watchdog (guest, 30 s) is the
        # never-strand backstop.
        fs_drained = self._fs_drain_enabled()
        p0_rb = self._phase0_begin("rollback", "rollback", label,
                                   inplace=True, drained=bool(fs_drained))
        p0_stage = "drain_wait" if fs_drained else "pause_patch"
        p0_drain_t0 = self._phase0_begin("rollback", p0_stage, label,
                                         drained=bool(fs_drained))
        t0 = time.perf_counter()
        fs_drain = None
        if fs_drained:
            fs_drain = self._wait_rb_synced(seq)
        else:
            self.fc("PATCH", "/vm", {"state": "Paused"})
        self._phase0_end("rollback", p0_stage, label, p0_drain_t0,
                         drained=bool(fs_drained))
        root = self.ckpt_root[label]
        tail_us = 0
        tail_harvest = None
        if self._block():
            # The block arm's CAS lags the live upper: post-checkpoint
            # guest writes (the dirty tail — the reset dig edits right up
            # to the rollback boundary) are invisible to the CAS delta.
            # The restore path discards them with the rebound upper; the
            # in-place apply must SEE them to undo them — checkpoint first
            # (materialize the tail), then roll back. The fs arm's CAS is
            # op-synchronous: no tail, no pre-checkpoint.
            # p57: under the async-harvest knob this stays SYNCHRONOUS by
            # design (spec hazard 8 — the delta needs the landed
            # before-tree; rollback walls do not improve): capture then
            # land in the same pause. The daemon's capture verb
            # force-lands the prior capture first (latest-only).
            if self._async_harvest():
                p0_bc_t0 = self._phase0_begin("rollback", "block_capture",
                                              label)
                rep = json.loads(self.api(
                    "POST", "/api/v2/agentvfs/block/capture") or "{}")
                self._phase0_end("rollback", "block_capture", label, p0_bc_t0)
                if not rep.get("seq"):
                    raise RuntimeError(f"inplace pre-capture failed: {rep}")
                p0_bl_t0 = self._phase0_begin("rollback", "block_land", label)
                landed = json.loads(self.api(
                    "POST", "/api/v2/agentvfs/block/land") or "{}")
                self._phase0_end("rollback", "block_land", label, p0_bl_t0)
                if not landed.get("root"):
                    raise RuntimeError(f"inplace pre-capture land failed: {landed}")
                rep = landed
                self.pending_land = None
                self.pending_capture_seq = None
                self.landed_root = landed.get("root")
            else:
                p0_bc_t0 = self._phase0_begin("rollback", "block_checkpoint",
                                              label)
                rep = json.loads(self.api("POST", "/api/v2/agentvfs/checkpoint") or "{}")
                self._phase0_end("rollback", "block_checkpoint", label,
                                 p0_bc_t0)
                if not rep.get("root"):
                    raise RuntimeError(f"inplace pre-checkpoint failed: {rep}")
            tail_harvest = rep.get("harvest")
            tail_us = (time.perf_counter() - t0) * 1e6
        p0_api_t0 = self._phase0_begin("rollback", "inplace_rollback_api",
                                       label)
        rep = json.loads(self.api("POST", "/api/v2/agentvfs/rollback",
                                  {"root": root, "include_delta": True,
                                   # the fs arm has no rb-pack consumer (the
                                   # drained swap IS the apply) — skip the
                                   # assembly; the block arm's guest applies
                                   # from the pack, unchanged.
                                   "include_rb_pack": self._block()}) or "{}")
        self._phase0_end("rollback", "inplace_rollback_api", label, p0_api_t0)
        ops = (rep.get("delta") or {}).get("ops")
        # Phase 40: the verb's open-fd witness — every file with a WRITABLE
        # handle riding the swap (path, daemon fds, rewound flag) — the
        # kept-open-fd wholesale-resurrection risk set. Evidence, not a
        # gate: the dig's tickers hold logs open by design, so a non-empty
        # witness is expected; it makes the risk window enumerable in
        # verbs-detail.jsonl instead of invisible.
        open_rewound = (rep.get("delta") or {}).get("open_rewound") or []
        # Phase 43 gate A (the drain's precondition): the block arm's
        # control plane is mounted READ-ONLY — a non-empty witness means a
        # guest wrote through it, the harvest-reconciliation constraint is
        # broken, and the drain's closure proof is void. Fail loudly. The
        # fs arm keeps the witness as evidence (the p40 boundary class).
        if self._block() and open_rewound:
            raise RuntimeError(
                f"block-arm in-place rollback: open_rewound must be [] "
                f"(RO control plane), got {open_rewound}")
        # Phase 34: a v2 pack carries the op-order section — the serial
        # manifest channel (RBCHUNK pacing + tty echo) is skipped entirely;
        # the guest applies from the pack alone.
        pack_manifest = bool((rep.get("delta") or {}).get("pack_manifest"))
        if rep.get("head") != root or ops is None:
            raise RuntimeError(f"inplace rollback verb failed: {rep}")
        # p57: the swap headed the branch ref at the TARGET root — re-base
        # the pairing tracker (the tail pre-capture's land root is history;
        # the next armed checkpoint's pre-flight check expects the target).
        self.landed_root = root
        t_verb = (time.perf_counter() - t0) * 1e6
        if not fs_drained:
            p0_resume_t0 = self._phase0_begin("rollback", "resume_patch",
                                              label)
            self.fc("PATCH", "/vm", {"state": "Resumed"})
            self._phase0_end("rollback", "resume_patch", label, p0_resume_t0)
        rb_ready = False
        if self._block():
            if pack_manifest:
                rb_ready = True
            else:
                p0_chunks_t0 = self._phase0_begin("rollback", "rb_chunks",
                                                  label)
                b64 = base64.b64encode(_rb_tsv(ops).encode()).decode()
                # Chunked + paced ahead of the GO: the guest tty's canonical
                # line cap (~4095 B) and input queue make a single-line token
                # unsafe at dig-sized deltas; the driver accumulates RBCHUNK
                # lines and the GO's bare "rb" token applies them.
                for i in range(0, len(b64), 3000):
                    os.write(self.fifo_fd, f"RBCHUNK {b64[i:i+3000]}\n".encode())
                    time.sleep(0.008)
                self._phase0_end("rollback", "rb_chunks", label,
                                 p0_chunks_t0)
                rb_ready = True
        resume = extra.get("resume_step")
        self._restore_n = getattr(self, "_restore_n", 0) + 1
        # lin:inplaceN (Phase 37), not lin:restoreN: the lineage token
        # names the rollback's MODE so the guest driver's ticker probes
        # resolve their mode-conditional expectation (expect_inplace) —
        # a VM restore rewinds the driver's memory and re-pins the flag
        # from THIS GO, so the mode must ride every rollback GO.
        p0_go_t0 = self._phase0_begin("rollback", "go_write", label)
        os.write(self.fifo_fd,
                 f"GO {seq} {resume if resume is not None else '-'}"
                 f" lin:inplace{self._restore_n}{' rb' if rb_ready else ''}\n".encode())
        self._phase0_end("rollback", "go_write", label, p0_go_t0)
        if fs_drained:
            # The drain's guarantee window is ack→GO: the guest's 30 s
            # watchdog firing inside it CONTs the workload mid-verb — the
            # swap stays atomic and valid, but the closure proof is void
            # (the block arm's gate-A stance: fail loudly).
            glog = (self.sandbox / "guest.log").read_text(errors="replace")
            if "RBDRAIN_WATCHDOG fired=1" in glog:
                raise RuntimeError(
                    "fs drain watchdog fired inside the ack→GO window — "
                    "the drain's closure proof is void")
        if self._block():
            p0_apply_t0 = self._phase0_begin("rollback", "apply_wait", label)
            apply_us, drain = self._wait_rb_applied()
            self._phase0_end("rollback", "apply_wait", label, p0_apply_t0,
                             apply_us=int(apply_us))
        else:
            apply_us, drain = 0, None
        m = {
            "verb": "rollback", "label": label, "inplace": True,
            "latency_us": int((time.perf_counter() - t0) * 1e6),
            "tail_us": int(tail_us), "verb_us": int(t_verb),
            "apply_us": int(apply_us),
            # p57: the force-land fields when a CAPTURED label raced the
            # rollback (the synchronous land the spec requires), else absent
            **(forced or {}),
            # Phase 43: the drain's RBDRAIN fields + the guest-measured
            # drain cost (stop sweep + apply), when armed
            **({"drain": drain,
                "drain_us": int((drain["stop_ms"] + drain["apply_ms"]) * 1000)}
               if drain else {}),
            # p122: the fs arm's drain rides the same fields (stop + sync;
            # there is no apply phase — the swap IS the apply)
            **({"drain": fs_drain,
                "drain_us": int((fs_drain["stop_ms"] + fs_drain["sync_ms"]) * 1000)}
               if fs_drain else {}),
            # Phase 34 tail breakdown: the tail checkpoint's harvest stage
            # counters (copy/parse/apply; residual = commit+overhead)
            **({"tail_harvest": tail_harvest} if tail_harvest else {}),
            "delta_ops": len(ops), "pack_manifest": pack_manifest, "status": "ok",
            "open_rewound": open_rewound, "open_rewound_n": len(open_rewound),
            "store_bytes_delta": 0, "rss_bytes_delta": 0,
        }
        self._phase0_end("rollback", "rollback", label, p0_rb,
                         status=m["status"], inplace=True,
                         latency_us=m["latency_us"],
                         drained=bool(fs_drained))
        return m

    def _rbdrain_enabled(self):
        """Phase 43: the guest-side drain — default ON on the block arm
        (the driver arms by verb when block_sync); AGENTVFS_FC_RBDRAIN=0
        rides asrbdrain=0 in the boot args (the continuity-control A/B).
        Requires the compiled helper (asrbapply=0 disables both — the
        python apply has no drain mode)."""
        return (self._block()
                and os.environ.get("AGENTVFS_FC_RBDRAIN") != "0"
                and os.environ.get("AGENTVFS_FC_RBAPPLY") != "0")

    def _fs_drain_enabled(self):
        """p122: the fs arm's drained in-place rollback. Arms when the fs
        in-place mode is active (post-flip default; AGENTVFS_FC_ROLLBACK=
        restore opts out of in-place entirely — no drain either) and
        AGENTVFS_FC_RBDRAIN != 0 (=0 rides asfsdrain=0 — the witness-only
        pre-p122 posture, the resurrection spike's negative control).
        Unlike the block arm, no rbapply helper is needed: the fs drain
        is quiesce+sync only (no apply phase — the swap IS the apply)."""
        return (not self._block()
                and self._rollback_inplace_enabled()
                and os.environ.get("AGENTVFS_FC_RBDRAIN") != "0")

    def _wait_rb_synced(self, seq, timeout_s=45):
        """p122: the fs drain's ack — the driver's RBDRAIN_SYNCED line for
        THIS verb. The ack is seq-tagged because the driver arms the drain
        inside wait_go, so the ack prints BEFORE the verb's ATVERB: a
        count-based wait races (the line is already in the log when the
        host sees the ATVERB), the seq tag never does. Returns the parsed
        drain dict (n/stop_ms/sync_ms). The guest's
        30 s dead-man watchdog bounds the sweep; an ack that never arrives
        means the sweep failed loudly guest-side — raise WITHOUT issuing
        the verb (no swap happened, the watchdog CONTs)."""
        log = self.sandbox / "guest.log"
        want = f"RBDRAIN_SYNCED seq={seq} "
        t0 = time.perf_counter()
        while time.perf_counter() - t0 < timeout_s:
            time.sleep(0.05)
            text = log.read_text(errors="replace")
            for line in text.splitlines():
                if line.startswith(want):
                    return self._parse_rbdrain(line)
            if "RBDRAIN_WATCHDOG fired=1" in text:
                raise RuntimeError(
                    "the fs drain's dead-man watchdog fired before the ack")
        raise TimeoutError(f"RBDRAIN_SYNCED seq={seq} never appeared in guest.log")

    @staticmethod
    def _parse_rbdrain(line):
        """"RBDRAIN ops=N stop_ms=… held=H orphaned=O closed=C inplace=I
        shared=S viol=V apply_ms=…" → {field: int}."""
        out = {}
        for tok in line.split()[1:]:
            k, _, v = tok.partition("=")
            out[k] = int(v)
        return out

    def _wait_rb_applied(self, timeout_s=180):
        """Honest timing endpoint: the driver's RBAPPLIED marker in
        guest.log (counted — earlier rollbacks' markers are baseline).
        Phase 43: with the drain armed, the RBDRAIN line ahead of it is
        parsed and gate B asserted (viol == 0 ∧ held == orphaned + closed —
        the holder sweep is real and every recorded holder was orphaned or
        closed); returns (apply_us, drain-dict|None)."""
        log = self.sandbox / "guest.log"
        have = log.read_text(errors="replace").count("RBAPPLIED")
        have_drain = log.read_text(errors="replace").count("RBDRAIN ops=")
        t0 = time.perf_counter()
        while time.perf_counter() - t0 < timeout_s:
            time.sleep(0.05)
            if log.read_text(errors="replace").count("RBAPPLIED") > have:
                apply_us = (time.perf_counter() - t0) * 1e6
                drain = None
                if self._rbdrain_enabled():
                    text = log.read_text(errors="replace")
                    lines = [l for l in text.splitlines()
                             if l.startswith("RBDRAIN ops=")]
                    new = lines[have_drain:]
                    if not new:
                        raise RuntimeError(
                            "drain armed but no RBDRAIN line ahead of RBAPPLIED")
                    drain = self._parse_rbdrain(new[0])
                    if drain["viol"] != 0 or \
                            drain["held"] != drain["orphaned"] + drain["closed"]:
                        raise RuntimeError(f"RBDRAIN gate B failed: {drain}")
                    if "RBDRAIN_WATCHDOG" in text:
                        raise RuntimeError(
                            "the drain's dead-man watchdog fired")
                return apply_us, drain
        raise TimeoutError("RBAPPLIED never appeared in guest.log")

    def _rollback_file(self, label, extra):
        """Pre-opt eager path (AGENTVFS_FC_RESTORE=file): fresh daemon+FC
        on the same store, File-backend load of the raw mem file."""
        if self.pending_land:
            # p57: force-land first (promotes ckpt_root[label]).
            self._force_land("rollback-file")
        if self.pending_mem_land is not None:
            # --defer-land: belt-and-braces — file mode never defers
            # (defer needs live, live needs uffd), but the boundary
            # force-land stands anyway.
            self._force_land_mem("rollback-file")
        root = self.ckpt_root[label]
        vmstate = self.ckpt_snap[label]
        mem = self.sandbox / f"snap-{label}.mem"
        p0_rb = self._phase0_begin("rollback", "rollback", label)
        p0_fs_t0 = self._phase0_begin("rollback", "fs_rollback_api", label)
        t0 = time.perf_counter()
        resp = self.api("POST", "/api/v2/agentvfs/rollback", {"root": root})
        t_fs = (time.perf_counter() - t0) * 1e6
        self._phase0_end("rollback", "fs_rollback_api", label, p0_fs_t0)
        # p57: the rollback verb heads the branch ref at the TARGET root —
        # re-base the pairing tracker (same as the uffd restore flavor).
        self.landed_root = root
        p0_kill_t0 = self._phase0_begin("rollback", "kill_active", label)
        t1 = time.perf_counter()
        self._kill_active()
        self._phase0_end("rollback", "kill_active", label, p0_kill_t0)
        p0_nyd_t0 = self._phase0_begin("rollback", "nydusd", label)
        self.nydusd_proc = self._start_nydusd(self.sandbox)
        self._phase0_end("rollback", "nydusd", label, p0_nyd_t0)
        p0_fc_t0 = self._phase0_begin("rollback", "fc", label)
        self.fc_proc, self.fifo_fd = self._start_fc(self.sandbox)
        self._phase0_end("rollback", "fc", label, p0_fc_t0)
        self.act = self.sandbox
        if self._block():
            # Phase 25: same upper rebind as the uffd path.
            p0_br_t0 = self._phase0_begin("rollback", "block_rebind", label)
            self._block_rebind_upper(root, extra.get("restore_paths", ()))
            self._phase0_end("rollback", "block_rebind", label, p0_br_t0)
        p0_load_t0 = self._phase0_begin("rollback", "snapshot_load", label)
        t2 = time.perf_counter()
        # TRACK: same restore-body flag as the uffd rollback path (the
        # file-mode restore is also a fresh FC process).
        file_load_body = {
            "snapshot_path": str(vmstate),
            "mem_backend": {"backend_path": str(mem), "backend_type": "File"},
            "resume_vm": True}
        if self._track_dirty():
            file_load_body["track_dirty_pages"] = True
        load_resp = self.fc("PUT", "/snapshot/load", file_load_body)
        t_load = (time.perf_counter() - t2) * 1e6
        self._phase0_end("rollback", "snapshot_load", label, p0_load_t0)
        resume = extra.get("resume_step")
        seq_k = self.ckpt_seq[label]
        self._restore_n = getattr(self, "_restore_n", 0) + 1
        p0_go_t0 = self._phase0_begin("rollback", "go_write", label)
        os.write(self.fifo_fd,
                 f"GO {seq_k} {resume if resume is not None else '-'}"
                 f" lin:restore{self._restore_n}\n".encode())
        self._phase0_end("rollback", "go_write", label, p0_go_t0)
        # the restored VM's memory == this manifest's content (file mode
        # always Full-splits, but keep the tracker truthful — depth from
        # the real head, as on the uffd path)
        self.mem_base = self.ckpt_manifest[label]
        p0_md_t0 = self._phase0_begin("rollback", "mem_depth_promote",
                                      label)
        self._mem_depth_promote(self.mem_base)
        self._phase0_end("rollback", "mem_depth_promote", label, p0_md_t0)
        m = {
            "verb": "rollback", "label": label,
            "latency_us": int((time.perf_counter() - t0) * 1e6),
            "fs_us": int(t_fs), "respawn_us": int((t2 - t1) * 1e6),
            "load_us": int(t_load),
            "status": "ok", "rollback_resp": resp[:200],
            "store_bytes_delta": 0, "rss_bytes_delta": 0,
        }
        self._phase0_end("rollback", "rollback", label, p0_rb,
                         status=m["status"], latency_us=m["latency_us"])
        return m

    # ---------------------------------------------------------- fork
    def _fork(self, extra):
        """Lazy children from the last checkpoint (gate9d D5 shape): each
        child gets a layered store, daemon and FC; the default family serve
        shares one memsnap process on the checkpoint manifest + parent store.
        Restore uses the uffd backend (File + raw mem under FC_RESTORE=file),
        then GO with fork:len. Children replay the suffix and are discarded.
        AGENTVFS_FC_FORK_PSS=1 adds each child's final FC+nydusd PSS, or null
        if either process already exited.

        Latency note: BLOCKS until all children finish the suffix (the
        parent's GO goes out after) — the reference semantics the other
        VM arm (agentenv-fc) was aligned to; CRIU arms measure setup only
        and report children_done_us separately."""
        n = extra["n"]
        label = extra["label"]
        parent_ckpt = self.last_ckpt
        if parent_ckpt not in self.ckpt_snap:
            raise RuntimeError(
                "fork needs a RAM-bearing checkpoint; AGENTVFS_FC_CKPT=fs "
                "checkpoints are fs-only (a pure-inplace lineage never forks)")
        if self.pending_land:
            # p57: the fork's per-child upper copies read
            # uppers/upper-<proot>.img and the root — the triple artifacts
            # must be LANDED (named + committed) before the copies; the
            # artifacts are immutable once named, so the copies after the
            # force-land are safe to proceed in parallel with nothing.
            self._force_land("fork")
        if self.pending_mem_land is not None:
            # --defer-land: the children's memsnap serves read the
            # checkpoint manifest + chunks FROM THE PARENT STORE — a
            # pending capture's land must complete first.
            self._force_land_mem("fork")
        if parent_ckpt not in self.ckpt_manifest:
            # --defer-land: the fork checkpoint's mem land was lost (see
            # its checkpoint record's mem_land_error) — the children
            # would have no manifest to serve; fail before spawning.
            raise RuntimeError(
                f"fork checkpoint {parent_ckpt} has no landed memory "
                "manifest (its --defer-land land failed — see the "
                "checkpoint record's mem_land_error)")
        vmstate = self.ckpt_snap[parent_ckpt]
        manifest = self.ckpt_manifest[parent_ckpt]
        # manifest v4: the fork point's real depth — the children's serves
        # and (on the parent's continuation) the next Diff's inheritance
        # all chain from this manifest, so the tracker reads its head.
        self._mem_depth_promote(manifest)
        use_uffd = self.restore_mode != "file"
        # p119: the fs/uffd arm collapses the per-child serves into ONE
        # family serve by default (=0 restores per-child serves; the block
        # arm's fork path is untouched and stays per-child).
        family = (use_uffd and not self._block() and n >= 1
                  and self._fc_family_serve())
        family_serve = None
        family_log = self.sandbox / f"{label}-family" / "serve-family.log"
        mem = self.sandbox / f"snap-{parent_ckpt}.mem"  # file fallback only
        suffix = self.run_dir / f"fork-{label}-suffix.jsonl"
        fork_len = (len(suffix.read_text().splitlines()) if suffix.exists()
                    else 12)
        if family:
            fork_mode = "uffd_family_serve"
        elif use_uffd:
            fork_mode = "uffd_per_child_serve"
        elif self._block():
            fork_mode = "file_block"
        else:
            fork_mode = "file_per_child_serve"
        p0_fork = self._phase0_begin("fork", "fork", label, n=n,
                                     fork_len=fork_len, use_uffd=use_uffd,
                                     family_serve=bool(family),
                                     restore_mode=self.restore_mode,
                                     mode=fork_mode)
        p0_setup_t0 = self._phase0_begin("fork", "setup", label)
        t0 = time.perf_counter()
        children = []
        for i in range(1, n + 1):
            cdir = self.sandbox / f"{label}-c{i}"
            cdir.mkdir(parents=True)
            cfg = {
                "version": 2,
                "backend": {"type": "localfs",
                            "localfs": {"dir": str(self._fixture_blobs())}},
                "cache": {"type": "blobcache", "compressed": False,
                          "validate": False,
                          "filecache": {"work_dir": str(self._dax_cache_dir(cdir / "cache"))}},
                "rafs": {"mode": "direct", "validate": False,
                         "enable_xattr": True, **self._rafs_prefetch()},
                "agentvfs": {"store": str(cdir / "store"),
                             "branch": "main",
                             "entry_timeout_secs": self._fuse_timeouts()[0],
                             "attr_timeout_secs": self._fuse_timeouts()[1],
                             "parent_store": str(self._store()),
                             # p91: fork children under DAX need the full
                             # mark config — the restored guest holds cached
                             # S_DAX state from the parent's mount and will
                             # SETUPMAPPING-marked inodes; a child daemon
                             # without it answers ENOSYS under a live guest.
                             # (Same values as the parent's _write_cfg.)
                             **({"dax": True,
                                 "dax_prefixes": json.loads(os.environ.get(
                                     "AGENTVFS_FC_DAX_PREFIXES",
                                     '["/opt/miniconda3", "/usr"]')),
                                 "dax_exclude_prefixes": json.loads(os.environ.get(
                                     "AGENTVFS_FC_DAX_EXCLUDES",
                                     '["/opt/miniconda3/conda-meta"]'))}
                                if self._dax() and not self._block() else {}),
                             # Phase 25: fork children get their own
                             # images_dir; their upper is a per-child copy
                             # of the fork checkpoint's (bound below).
                             # p59c: the capture relocation knob applies
                             # here too — each child daemon pid-namespaces
                             # its own run subdir under the shared
                             # AGENTVFS_FC_CAPTURE_DIR. p60a: the builder
                             # writeback pacer applies here too (each
                             # child daemon builds its own images). p60b:
                             # so does the build-debounce window. p61: so
                             # does the lazy-build kick suppression.
                             **({"block": {"images_dir": str(cdir / "images"),
                                           "upper_mb": self._block_upper_mb(),
                                           **({"capture_dir": self._capture_dir()}
                                              if self._capture_dir() else {}),
                                           **({"build_pacer": True}
                                              if self._build_pacer() else {}),
                                           **({"build_debounce_ms":
                                               self._build_debounce_ms()}
                                              if self._build_debounce_ms() else {}),
                                           **({"lazy_build": True}
                                              if self._lazy_build() else {})}}
                                if self._block() else {})},
            }
            (cdir / "cfg.json").write_text(json.dumps(cfg))
            children.append({"idx": i, "dir": cdir, "fifo_fd": None,
                             "fc": None, "nydusd": None, "serve": None,
                             "load_us": None, "load_resp": ""})

        # Phase 25 block mode: the fork generation's base image once +
        # per-child upper copies; the children restore SEQUENTIALLY under
        # block_lock between the repoint and the load (the vmstate's
        # recorded vdb path is the parent's upper.img symlink — repointed
        # per child, then pointed back at the parent's live upper before
        # the GO loop; a running FC holds its drive inode open, so the
        # parent and earlier children are undisturbed).
        block_lock = threading.Lock()
        if self._block():
            proot = self.ckpt_root[parent_ckpt]
            images = self.sandbox / "images"
            # vda stays at the lineage's birth image (physical-stability
            # rule) — the children's warm caches match it. Per-child upper
            # copies of the fork checkpoint's triple artifact:
            for c in children:
                cimg = c["dir"] / "images"
                (cimg / "uppers").mkdir(parents=True, exist_ok=True)
                copy = cimg / "uppers" / "upper-copy.img"
                sh(["cp", "--sparse=always",
                    str(images / "uppers" / f"upper-{proot}.img"), str(copy)])
                # single-file restores ride the PARENT daemon (the child
                # daemon does not exist yet); the copy is offline either way.
                self._block_restore_paths(copy, extra.get("restore_paths", ()))
                os.symlink("uppers/upper-copy.img", cimg / "upper.img")
                c["block_upper_copy"] = copy
        self._phase0_end("fork", "setup", label, p0_setup_t0)

        # p119 family serve: ONE process owns every child's pair. All its
        # sockets are bound before the children spawn (the children's
        # nydusd/FC connect to their own pair unchanged); tracked on the
        # side — c["serve"] stays None so the per-child wait and cleanup
        # skip it.
        if family:
            p0_fam_t0 = self._phase0_begin("fork", "family_serve", label)
            family_serve = self._start_serve_family(
                manifest, self._store(), [c["dir"] for c in children],
                family_log)
            self._phase0_end("fork", "family_serve", label, p0_fam_t0)

        def spawn(c):
            cdir = c["dir"]
            p0_cs_t0 = self._phase0_begin("fork", "child_spawn", label,
                                          idx=c["idx"])
            c["serve"] = (self._start_serve(manifest, self._store(), cdir)
                          if use_uffd and family_serve is None else None)
            c["nydusd"] = self._start_nydusd(cdir, cdir / "serve-backend.sock"
                                             if use_uffd else None)
            c["fc"], c["fifo_fd"] = self._start_fc(cdir, cdir / "guest.log")
            self._phase0_end("fork", "child_spawn", label, p0_cs_t0,
                             idx=c["idx"])
            tL = time.perf_counter()
            p0_cl_t0 = self._phase0_begin("fork", "child_load", label,
                                          idx=c["idx"])
            lr = None
            def do_load():
                nonlocal lr
                # TRACK: same restore-body flag as the rollback paths (the
                # child is a fresh FC process too).
                body = {
                    "snapshot_path": str(vmstate),
                    "mem_backend": {"backend_path": str(
                                        cdir / "serve.sock" if use_uffd else mem),
                                    "backend_type": "Uffd" if use_uffd else "File"},
                    "resume_vm": True}
                if self._track_dirty():
                    body["track_dirty_pages"] = True
                lr = subprocess.run(
                    ["curl", "-sS", "--unix-socket", str(cdir / "fc.sock"),
                     "-X", "PUT", "-H", "Content-Type: application/json",
                     "--data-raw", json.dumps(body),
                     "http://localhost/snapshot/load"],
                    capture_output=True, text=True)
            if self._block():
                with block_lock:
                    link = self.sandbox / "images" / "upper.img"
                    if link.exists() or link.is_symlink():
                        link.unlink()
                    os.symlink(str(c["block_upper_copy"]), link)
                    do_load()
            else:
                do_load()
            c["load_us"] = int((time.perf_counter() - tL) * 1e6)
            c["load_resp"] = lr.stdout[:200]
            self._phase0_end("fork", "child_load", label, p0_cl_t0,
                             idx=c["idx"])

        # spawn+load all children in PARALLEL — the serialized daemon/FC/
        # socket waits were ~1-2 s of the fork wall (agentenv's POST /fork
        # spawns server-side concurrently). Errors are collected and raised
        # after the joins so the finally below still kills partial spawns.
        # GOs still go out only after ALL loads (the loop below) — resume
        # order semantics unchanged.
        p0_sj_t0 = self._phase0_begin("fork", "spawn_join", label)
        errs = []
        threads = []
        for c in children:
            def spawn_guarded(c=c):
                try:
                    spawn(c)
                except Exception as e:  # noqa: BLE001
                    errs.append(f"c{c['idx']}: {type(e).__name__}: {e}")
            threads.append(threading.Thread(target=spawn_guarded))
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        self._phase0_end("fork", "spawn_join", label, p0_sj_t0)
        if errs:
            # a spawn error aborts before the run-loop try below: kill the
            # family serve here so the abort cannot orphan it
            if family_serve is not None and family_serve.poll() is None:
                family_serve.kill()
            raise RuntimeError(f"fork child spawn failed ({'; '.join(errs)})")
        if self._block():
            # The parent's live-upper binding is restored before any parent
            # checkpoint could read it (the adapter is sequential between
            # verbs; the parent's open drive FD was never disturbed).
            link = self.sandbox / "images" / "upper.img"
            if link.exists() or link.is_symlink():
                link.unlink()
            os.symlink(self._block_live_upper, link)
        try:
            p0_go_t0 = self._phase0_begin("fork", "go", label)
            for c in children:
                # children restore from the parent CHECKPOINT's snapshot —
                # they wait at that checkpoint's seq, and must resume AFTER
                # the fork verb or they re-post it and park forever
                seq_k = self.ckpt_seq[parent_ckpt]
                os.write(c["fifo_fd"],
                         f"GO {seq_k} {extra['pc'] + 1} fork:{fork_len}\n".encode())
            self._phase0_end("fork", "go", label, p0_go_t0)
            p0_wait_t0 = self._phase0_begin("fork", "children_wait", label)
            done_deadline = time.time() + wait_done_timeout_s(600)
            per_child = []
            for c in children:
                text = ""
                while time.time() < done_deadline:
                    try:
                        text = (c["dir"] / "guest.log").read_text(errors="replace")
                    except FileNotFoundError:
                        text = ""
                    # p107: fork children ride the wedge self-report — a
                    # wedged child fails the verb in seconds with the
                    # evidence archived, not the 600 s deadline
                    _scan_fork_children(children, label, self.run_dir,
                                        {c["idx"]: text})
                    if c.get("wedged"):
                        break
                    if "ASRUN_DONE" in text or "CHILD_DONE" in text:
                        c["done_seen"] = True
                        break
                    time.sleep(0.5)
                done_at = time.perf_counter()
                done_mono = time.monotonic()
                store_bytes = int(sh_out(["du", "-sb", str(c["dir"] / "store")]).split()[0]) \
                    if (c["dir"] / "store").exists() else 0
                pss = None
                if os.environ.get("AGENTVFS_FC_FORK_PSS") == "1":
                    parts = [self._proc_pss_bytes(c["fc"]),
                             self._proc_pss_bytes(c["nydusd"])]
                    pss = sum(parts) if all(part is not None for part in parts) else None
                # the serve prints SERVED when its streams are gone:
                # kill the VMM+daemon, then let the serve exit on its own
                for p in (c["fc"], c["nydusd"]):
                    if p and p.poll() is None:
                        p.kill()
                served = None
                if c.get("serve") is not None:
                    try:
                        c["serve"].wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        c["serve"].kill()
                    try:
                        serve_text = (c["dir"] / "serve.log").read_text(errors="replace")
                        self._record_serve_thint(manifest, serve_text)
                        sm = re.search(r"^SERVED faults=\d+ pages=\d+ bytes=(\d+)",
                                       serve_text, re.M)
                        served = int(sm.group(1)) if sm else None
                    except OSError:
                        pass
                rec = {
                    "idx": c["idx"], "load_us": c["load_us"],
                    "done_us": int((done_at - t0) * 1e6),
                    "store_bytes": store_bytes,
                    "served_bytes": served,
                    "done": "ASRUN_DONE" in text or "CHILD_DONE" in text,
                    "wedged": bool(c.get("wedged")),
                }
                if os.environ.get("AGENTVFS_FC_FORK_PSS") == "1":
                    rec["pss_bytes"] = pss
                self._phase0_event(
                    "fork", "child_done", label, ts=done_mono,
                    idx=c["idx"], done_us=rec["done_us"],
                    load_us=rec["load_us"], done=rec["done"],
                    wedged=rec["wedged"])
                per_child.append(rec)
            self._phase0_end("fork", "children_wait", label, p0_wait_t0)
            if family_serve is not None:
                # p119: one wait for the whole family — every child's
                # fc+nydusd are dead by now, so the family serve's streams
                # are all gone and it exits on its own; per-child
                # served_bytes comes from the SERVED_CHILD rollup lines
                # (1-based child = pair order), None where a child has
                # none.
                p0_fw_t0 = self._phase0_begin("fork", "family_serve_wait",
                                              label)
                try:
                    family_serve.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    family_serve.kill()
                try:
                    ftext = family_log.read_text(errors="replace")
                except OSError:
                    ftext = ""
                self._record_serve_thint(manifest, ftext)
                served_by_child = {
                    int(m.group(1)): int(m.group(2))
                    for m in re.finditer(
                        r"^SERVED_CHILD child=(\d+) faults=\d+ pages=\d+ "
                        r"bytes=(\d+)", ftext, re.M)
                }
                for rec in per_child:
                    rec["served_bytes"] = served_by_child.get(rec["idx"])
                self._phase0_end("fork", "family_serve_wait", label, p0_fw_t0)
        finally:
            if family_serve is not None and family_serve.poll() is None:
                family_serve.kill()
            for c in children:
                for p in (c["fc"], c["nydusd"], c.get("serve")):
                    if p and p.poll() is None:
                        p.kill()
                if c["fifo_fd"] is not None:  # None if its spawn thread failed
                    try:
                        os.close(c["fifo_fd"])
                    except OSError:
                        pass
                import shutil as _shutil
                # preserve child logs for forensics before removing the dir
                for lf in ("guest.log", "serve.log"):
                    src = c["dir"] / lf
                    if src.exists():
                        try:
                            _shutil.copy2(src, self.run_dir / "run"
                                          / f"{lf[:-4]}-{label}-c{c['idx']}.log")
                        except OSError:
                            pass
                if phase0_enabled():
                    src = c["dir"] / "nydusd.stderr.log"
                    if src.exists():
                        try:
                            _shutil.copy2(
                                src, self.run_dir / "run"
                                / f"nydusd-{label}-c{c['idx']}.stderr.log")
                        except OSError:
                            pass
                # AGENTVFS_FC_KEEP keeps the whole sandbox, child stores
                # included (offline fork-children analysis needs them).
                if not os.environ.get("AGENTVFS_FC_KEEP"):
                    _shutil.rmtree(c["dir"], ignore_errors=True)
            # p119: preserve the family serve log alongside the per-child
            # ones (it lives outside the removed child dirs)
            import shutil as _shutil
            if family_serve is not None and family_log.exists():
                try:
                    _shutil.copy2(family_log, self.run_dir / "run"
                                  / f"serve-family-{label}.log")
                except OSError:
                    pass
        latency_us = int((time.perf_counter() - t0) * 1e6)
        status = "ok" if all(c["done"] for c in per_child) else "failed"
        self._phase0_end("fork", "fork", label, p0_fork, mode=fork_mode,
                         status=status, latency_us=latency_us,
                         children=len(per_child),
                         children_done=sum(1 for c in per_child
                                           if c["done"]))
        return {
            "verb": "fork", "label": label, "n": n,
            "resume_step": extra["pc"] + 1, "fork_len": fork_len,
            "latency_us": latency_us,
            "status": status,
            "children": per_child,
            "store_bytes_delta": sum(c["store_bytes"] for c in per_child),
            "rss_bytes_delta": 0,
        }
