# Phase 42+ design: the block-arm guest-side drain

- Date: 2026-08-19
- Status: design approved for spike (Phase 42)
- Closes: the Phase 39 recorded residual (kept-open-fd / mmap guest-state
  resurrection) — on the block arm, structurally.

## Problem

fs-arm in-place rollback is defeated wholesale by guest-dirty pages on
kept-open fds / MAP_SHARED mappings: WRITEBACK_CACHE is negotiated, virtio-fs
has no notify channel in this stack, and guest dirty pages are
fs-arm-invisible — never staged, never in CAS, never in the delta — so they
re-flush over the rewound tree (the p40 `rewound=false` boundary class). The
Phase 40 witness (`delta.open_rewound`) names the vectors but cannot fix them;
the record names the block arm's guest-side apply as the structural answer.

The block arm does **not** close the class today either: its apply is in-place
(`rbapply.c` — `open(O_CREAT|O_WRONLY|O_TRUNC)`, same inode, same page-cache
identity), so a kept-open fd writes post-thaw at its stale f_pos (NUL-hole
class) and a MAP_SHARED writer re-dirties stale content over the rewound
prefix (or SIGBUS past the truncated EOF). Bounded vs. the fs arm's wholesale
resurrection, but the rollback is still defeated.

## Evidence anchors

- Residual: `docs/explore.md` "What Remains Open / Recorded residual (Phase 39)".
- Witness: `src/agentvfs/src/vfs.rs` `rollback_with_delta` → `open_rewound`;
  exposed via `src/vendor/nydus/service/src/fs_service.rs`; gated by the p40
  spike (`scripts/spike/p40-stale-write-hole.sh`) on `/p40/fpos.log fds=[8]
  rewound=false`.
- Block-arm topology (`benchmarks/agent-state/block-overlay-initrd.sh`): guest
  root = overlayfs (lower = RO base ext4 on vda, upper = RW ext4 on vdb at
  `/mnt/rwupper`); the virtio-fs CAS serve is side-mounted READ-ONLY at
  `/mnt/agentvfs`. All workload writes land on the guest-owned ext4 upper. DAX
  is config-off in block mode (`adapters_fc.py`).
- In-place flow today (`adapters_fc.py:_rollback_inplace`,
  `replay_driver.py`): driver FIFREEZEs the upper sb at the rollback ATVERB
  (Phase 34 freeze point — the host debugfs harvest needs jbd2-checkpointed
  home blocks); host pauses the VM, tail-checkpoints (harvest), runs the
  rollback verb (`include_delta` → swap + precise generation bump + v2 pack +
  `open_rewound`); resumes; GO carries `rb`; driver **thaws first**, then
  `rbapply` (`benchmarks/agent-state/rbapply.c`) applies the pack through the
  live overlay; `RBAPPLIED` is the host timing endpoint.
- Process topology (`guest-init.sh`): PID 1 = guest-init bash; the driver is
  its python3 child; workloads are synchronous children of the driver; tickers
  are `setsid`-detached and reparent to PID 1. During a verb window no step
  subprocess runs.

## The design

### Where the drain lives, and the exact sequence

**The drain lives entirely guest-side, in the two components that already
exist: `replay_driver.py` (sequencing) and `rbapply` (mechanism). The daemon
protocol is unchanged — zero `src/agentvfs` or `src/vendor` diff.** The host
adapter only arms and gates. No new guest agent, no new transport (the serial
FIFO stays), no new daemon verb: the Phase 33–35 pack and the Phase 34 freeze
point are reused as-is, and the Phase 40 witness is consumed as-is.

Key ordering insight: **quiesce processes before freezing the fs, never the
reverse.** Today's order (freeze → … → thaw → apply) has a release window:
writers blocked at `sb_start_write` during the freeze are released by FITHAW
and complete between thaw and apply — onto delta files (clobbered, then holed
by the fd) or onto non-delta files (a resurrection the delta cannot cover —
the write never reached the harvest). SIGSTOP-first empties the window by
construction: a task reaches state T only after its in-flight syscalls
complete, so at FIFREEZE there are zero in-flight writes and zero blocked
writers; FITHAW releases nothing.

New rollback sequence (block arm, in-place path; everything else unchanged):

1. **ATVERB(rollback)** — driver arms the drain (only when `block_sync` and
   verb == rollback; checkpoint/fork stay freeze-only — they discard nothing
   and must not pay a stop):
   a. Spawn the **dead-man watchdog**: `setsid` python one-liner, excluded
      from the sweep, cancel-file `/dev/shm/drain-cancel` (tmpfs — writable
      under the freeze). After 30 s of *guest-live* time (FC pause stops the
      guest clock): if no cancel file, best-effort FITHAW + SIGCONT-all. A
      misfire is harmless (CONT on a running task is a no-op; FITHAW on an
      unfrozen sb errors and is ignored).
   b. **Sweep**: iterate `/proc`, SIGSTOP every userspace pid except {self,
      PID 1, kernel threads (ppid 2), watchdog}. Two-pass rule: repeat until
      a full pass finds no new unstopped pid (absorbs fork races). Wait for
      every target to reach state T in `/proc/<pid>/stat` (30 s budget, sized
      past the p41 over-sleep anomaly like the p32 poll window; timeout =
      loud failure listing the unstoppable pids, watchdog un-wedges).
   c. `os.sync()` + **FIFREEZE** the upper sb (existing Phase 34 code).
      Instant now: no active writers, none blocked. Its role narrows to the
      jbd2 checkpoint the host harvest needs — plus a tripwire.
2. **Host (unchanged)**: FC pause → tail checkpoint (harvest of the frozen
   upper — now deterministic: the tree is process-stopped, not just
   fs-frozen) → rollback verb with `include_delta` → FC resume.
3. **GO rb** — driver:
   a. **FITHAW** (existing). Nothing is released — nobody was blocked at
      freeze entry.
   b. Spawn **`rbapply --drain`** (cwd `/`, not inherited `/testbed`) which:
      **sweeps** `/proc/*/fd` (readlink) and `/proc/*/maps` for every delta
      op path, recording `(pid, fd|map, path)` — the **guest-side witness**
      (all holders are stopped, so the set is stable; match by path; entries
      already suffixed ` (deleted)` flagged as pre-orphaned); **applies with
      inode replacement** for every File op: `mkstemp` in the same directory
      → write content → fchmod/fchown/utimens/xattr-sync on the temp →
      `rename(2)` over the path. Atomic per file; the rewound file gets a
      **fresh inode and fresh page-cache identity**; every kept-open fd and
      every MAP_SHARED mapping now points at an orphaned inode whose dirty
      pages flush to nowhere visible. `nlink > 1` files fall back to the
      in-place O_TRUNC apply with a `shared` count (hardlink groups can't be
      re-identified through one path — recorded residual). Symlink ops
      already replace; Mkdir/Delete unchanged. **Verifies**: re-walks every
      recorded holder — post-apply each must resolve to ` (deleted)` or
      ENOENT (closed, e.g. OOM-killed mid-window). Anything still resolving
      to a live delta path is a violation.
   c. rbapply prints `RBDRAIN ops=N stop_ms=… held=H orphaned=O closed=C
      inplace=I shared=S viol=V` then the usual `RBAPPLIED ops=N pack=1`.
      Any failure exits nonzero — a half-applied rollback is a wrong-state
      bug, never silent.
   d. Driver parses RBDRAIN, **SIGCONTs** the sweep set (ESRCH-tolerant),
      writes the cancel file, prints the timing split.
4. **Adapter** (`adapters_fc.py:_rollback_inplace`): passes no new tokens
   (the driver arms by verb); asserts **`open_rewound == []`** on the block
   arm; waits for RBDRAIN+RBAPPLIED; records `drain` fields into
   `verbs-detail.jsonl`.

What each mechanism does to each dirty-page class:

- **Kept-open-fd dirty pages**: flushed by the freeze pre-harvest (captured
  into the tail root, rewound by the delta), then the fd is **orphaned by
  replacement** — post-CONT writes die on the orphan inode (freed at close).
- **mmap dirty pages (MAP_SHARED)**: flushed by the freeze, then the mapping
  is **orphaned by replacement** — post-CONT dirtying flushes to the orphan;
  no SIGBUS (the orphan keeps its full size), no resurrection.
- **Flush-and-discard (drop_caches / per-inode invalidation): REFUTED** —
  mapped pages survive drop_caches; there is no syscall to revoke another
  process's dirty page; replacement makes it unnecessary.
- **Remap**: not a guest-memory remap — the rename is the
  page-cache-identity remap, the only "remap" a guest can apply to another
  process's fd/mmap without its cooperation.
- **cgroup v2 freezer vs SIGSTOP**: SIGSTOP chosen — no fixture cgroup
  plumbing; the two-pass sweep handles fork races directly; the cgroup
  freezer has the same D-state semantics anyway. Recorded as the
  production-grade alternative.
- Scope: the drain rides the **in-place** path only. The VM-restore envelope
  (`AGENTVFS_FC_ROLLBACK=restore`) is immune by construction (RAM rewind
  discards the dirty pages with the timeline); the drain arms harmlessly
  there — the stopped tasks die with the VM.

### Why the block arm can do this structurally and the fs arm cannot

**The block device boundary makes the guest the single writer domain, and a
single writer domain can be drained; FUSE splits the writer domain across the
trust boundary, and the drain primitives don't cross it.**

- Block arm: content authority for live writes IS the guest — every write,
  dirty page, and mmap dirty page is guest-kernel page-cache state on a
  guest-owned ext4 superblock. The guest can enumerate it (`/proc` fd/maps),
  flush it (sync/FIFREEZE), stop every producer (SIGSTOP), and re-identify it
  (rename) — all standard guest-local syscalls. The host CAS lags and catches
  up via freeze+harvest. A rollback can be a guest-side act with full VFS
  coherence.
- fs arm: content authority is the host daemon but dirty state is the
  guest's; the tree swap is a host-side act the guest never hears about, and
  even mainline `FUSE_NOTIFY_INVAL_*` only invalidates CLEAN caches — dirty
  pages are not revocable by design. The fs arm's honest options remain
  "restart the workload or pick the block arm" — what the witness recommends.
- Corollary: on the block arm, stop→freeze→harvest makes CAS state ≡ guest
  state at the rollback instant, so the delta covers EVERY dirty byte. On the
  fs arm guest-dirty pages are never staged, never in CAS, never in the delta
  (the p40 `rewound=false` class) — no apply can even name them.
- DAX: writable DAX is an fs-arm-only mechanism; on the block arm it cannot
  occur (config-off; overlayfs copy-up forces writable mmaps onto the ext4
  upper). The drain has no DAX interaction.

### The witness as a gate

Three assertions, in precondition→mechanism→demonstration order:

- **A. Precondition gate: `open_rewound == []` on every block-arm in-place
  rollback.** The control plane is mounted RO; a non-empty witness means a
  guest wrote through it — the harvest-reconciliation constraint is broken
  and the drain's closure proof is void. Fail loudly.
- **B. Mechanism gate: RBDRAIN `viol == 0` and `held == orphaned + closed` on
  every drained rollback.** `shared > 0` (hardlink fallback) reported openly,
  not gated to zero. `held` is expected non-zero whenever tickers ride a
  rollback — proving the sweep is real.
- **C. Class-demonstration gate (the p42 spike): byte-exact audits on the p40
  probe shapes, re-pointed at the block arm.** Drain ON: the kept-open fpos
  log and the MAP_SHARED ring read back byte-exactly the rewound content; the
  per-tick bash log is rewound and still growing. Drain OFF (`P42_DRAIN=0`):
  the pre-drain residual reproduces (fpos hole; mmap stale-content
  resurrection) — the A/B that makes the closure claim honest.

### Failure modes and edge cases

- **In-flight write at SIGSTOP**: completes before T; the all-T wait precedes
  the freeze; the write lands pre-harvest, is captured, and is rewound. This
  is why stop-first is load-bearing.
- **Workload writing during the drain window**: impossible by construction
  (all userspace stopped; only driver, watchdog, rbapply run; only rbapply
  touches delta paths). Today's freeze-first flow HAS this window; the drain
  closes it.
- **Mid-apply race from a watchdog misfire**: correctness survives —
  replacement is atomic per file; a CONT'd workload writes either the orphan
  (invisible) or the new inode (a legitimate post-rollback write). In-place
  O_TRUNC has no such property. Replacement also makes the apply idempotent
  and resumable after a kill — re-run rbapply.
- **OOM-killer**: SIGKILL wakes stopped tasks to die; dying holders close fds
  — counted `closed`, tolerated. OOM-kill of rbapply → per-file-atomic
  partial apply, no RBAPPLIED, host timeout, loud. OOM-kill of the driver →
  watchdog un-wedges at 30 s; the guest continues un-rolled-back but alive;
  the host's RBAPPLIED wait times out loud.
- **D-state unstoppable task**: sweep times out at 30 s with the pids named;
  watchdog un-wedges; dig fails loud. Unobserved on this workload; recorded.
- **Fork race / PID reuse**: two-pass sweep absorbs forks; PID reuse
  mid-window impossible (no forker running; rbapply's fresh pid excluded by
  the spawned-after-sweep rule).
- **Hard links (`nlink > 1`)**: replacing one path leaves the group's other
  paths on the old inode — a partial resurrection channel FOR THAT FILE.
  Fallback to in-place apply + `shared` count; a kept-open fd on a hardlinked
  file can still hole that one file (pre-drain bounded class, file-scoped).
  Recorded residual; the spike asserts `shared=0`.
- **cwd/exec of stopped processes**: a stopped process cwd'd into a
  delete-op dir sees getcwd ENOENT post-CONT — identical to today's delete-op
  behavior (Phase 38 class, already owned). rbapply spawns with cwd `/`.
- **Stopped tracer/tracee, job-control-stopped tasks**: SIGSTOP/SIGCONT
  idempotent-harmless; no ptracers in the dig. Recorded edge.
- **tmpfs/dev/proc writes during the window**: not upper state, never
  harvested, explicitly allowed (`/dev/shm` is the drain's scratch).
- **p41 over-sleep anomaly**: all drain polls use ≤100 ms intervals inside
  ≥30 s budgets (the p32 lesson), so a 10 s over-sleep delays but never
  wedges or falsely fails.
- **Latency**: stop+verify+cont at dig scale is tens of ms; the freeze and
  pack are already paid. Budgets frozen before the drain digs; the wall delta
  recorded openly (RBDRAIN carries `stop_ms/apply_ms/cont_ms`).

## Phased implementation plan

**Phase 42 — drain spike (mechanism-first, no production code touched).**
- New `scripts/spike/p42-block-drain.sh` — mini block-arm bring-up mirroring
  p40's structure (own probe initrd: busybox + overlay pair + RO
  control-plane mount, fresh mke2fs upper, `ensure_image` for the base), two
  in-place rollbacks under three live ticker shapes, drain sequenced in the
  init script (shell SIGSTOP sweep → freeze → verb → thaw → spike apply
  helper → verify → CONT).
- New `scripts/spike/p42probe.c` — p40probe.c plus an `mmap-ticker` mode:
  MAP_SHARED fixed 4 KiB window over a ≥4 KiB seed file, rewriting a counter
  record in place per tick (the strongest resurrection demonstrator; also the
  fs-arm's recorded MAP_SHARED leak shape). Keep `fpos-ticker`, `bash` shape,
  `nul-scan`.
- New spike-local `rbdrain-apply.c` (the Phase 43 rbapply drain-mode
  prototype: /proc sweep, replace-apply, RBDRAIN report), compiled in the
  spike like fc_fixture does.
- Gate: `P42_VERDICT[fixed]` — fpos and mmap logs byte-exactly the rewound
  content across both rollbacks; bash log rewound and growing; all tickers
  alive post-CONT; `open_rewound == []` on both verb responses; RBDRAIN
  `viol=0 ∧ held=orphaned+closed`. `P42_VERDICT[off]` (`P42_DRAIN=0`) — the
  pre-drain residual reproduced (fpos hole; mmap stale bytes), PASS-DEMO.
  ×3 fixed + ×1 off, walls recorded.

**Phase 43 — implementation (rbapply drain mode + driver sequencing +
adapter gating).**
- `benchmarks/agent-state/rbapply.c`: `--drain` mode (holder sweep,
  replace-apply, nlink>1 fallback, post-apply orphan verification, RBDRAIN
  report).
- `benchmarks/agent-state/replay_driver.py`: `_drain_stop_all()` /
  `_drain_cont_all()`, watchdog arm/cancel on `/dev/shm`, drain arming in
  `wait_go` for verb==rollback when `block_sync`, GO resequencing
  (thaw → apply → CONT), `asrbdrain=0` cmdline opt-out (mirrors
  `asrbapply=0`); `_rb_apply_helper` gains `cwd="/"` + `--drain`.
- `benchmarks/agent-state/adapters_fc.py`: default ON on the block arm
  (`AGENTVFS_FC_RBDRAIN=0` env A/B riding `asrbdrain` in boot args); assert
  `open_rewound == []` when `self._block()`; parse RBDRAIN, assert gate B;
  record `drain` fields + `drain_us` into `verbs-detail.jsonl`.
- `benchmarks/agent-state/rbapply_test.py`: host-side cases (replace-apply
  byte/metadata parity, nlink>1 fallback, orphan verification on synthetic
  /proc-shaped trees, RBDRAIN wire shape, pre-deleted holders).
- `benchmarks/agent-state/fc_fixture.sh`: no edit (the rbapply-newer re-pack
  trigger covers the rebuild); fixtures re-baked — the Phase 37 re-baseline
  lesson applies.
- Evidence: rbapply_test.py all-green; block reset dig ×3 26/26 drain-ON
  (RBDRAIN gates every rollback; dead_slots=0; walls vs the 279–407 ms
  pre-drain baseline, budget frozen pre-run); fs-arm dig 26/26 unchanged;
  drain-OFF block dig ×1 as the continuity-control.

**Phase 44 — the gate: witness-as-gate in the standing battery.**
- `scripts/gate24-block-hybrid.sh`: re-baseline with drain ON (Phase 37
  precedent — budgets frozen, fixtures re-baked first); rollback records
  carry the drain fields and the open_rewound==[]/RBDRAIN assertions.
  (Owner-call alternative: a new `scripts/gate26-block-drain.sh`.)
- Promote the p42 spike into the standing spike battery alongside p40/p41.
- Evidence: gate24 PASS + independent verification; p42 ×3 PASS archived;
  cargo suite 446/446 + clippy green throughout (zero daemon diff expected).

**Phase 45 — the record.**
- This spec; `docs/explore.md` phase entries 42–44 + the Phase 39 residual
  bullet amended (class CLOSED on the block arm; fs arm keeps the witness);
  Expected Progression tail extended; `benchmarks/agent-state/
  baselines-config.md` phase entry + knobs (`AGENTVFS_FC_RBDRAIN`,
  `asrbdrain`).

## Non-goals

- No daemon/protocol change, no new guest agent, no new transport.
- No fs-arm change. The fs arm keeps the Phase 40 witness as evidence; its
  fix remains workload restart or the block arm.
- No attempt to drain without stopping workloads (flush-and-discard,
  drop_caches, freeze-only): each refuted above with the mechanism cited.
