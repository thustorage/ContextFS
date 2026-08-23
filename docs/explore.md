# AgentVFS as a Writable Branchable Layer over RAFS

- Status: research sequence complete through Phase 40; p41 isolation ladder (29/29 CLEAN), p42 block-drain spike (3/3 fixed PASS + 1/1 off PASS-DEMO), and Phase 43 production drain wiring (block digs 26/26 ×3 drain-ON) landed 2026-08-19; Phase 44 gate24 re-baseline (drain-ON PASS 6/6 ×2) landed 2026-08-20 (second condensed revision, 2026-08-19); the p56–p58 capture arc spec'd 2026-08-21 (spec docs/superpowers/specs/2026-08-21-agentvfs-phase56-capture-arc-design.md); p56 (pre-fault stale-safe live capture) landed 2026-08-21 — the p49 oracle's prefault arm reads FRESH where live and stock read STALE; A/B regression PASS 6/6 + cost run 6/6 (baselines-config §4ag); p57 (block-arm async harvest) landed 2026-08-21 — validation PASS after three stamped-and-fixed rounds (§4aj); p58 (certified-window re-baseline) landed 2026-08-21 — control PASS 6/6, live A/B 3.55–3.95×, the live-ON gate FAILED c46 on max with the environment excuse expired; the block-arm live opt-in STANDS on regression-class evidence (§4ak, gate24 STAMPED #4); p59 (tail-storm mechanism) landed 2026-08-21 — posture fragility REFUTED by the injected-backlog A/B (both postures inflate 1.1–2.9 s under a held 2–4 GiB backlog; the law is builder-storm overlap ≥1.2 s or io.some ≥50 ⇒ inflated, exposure ≤0.5 s ⇒ flat; posture shifts exposure probability only), the `AGENTVFS_FC_CAPTURE_DIR` harvest relocation landed opt-in (copy/parse legs cured under saturation; the on-device land copy-back residual is the p60 candidate) (§4al, gate24 STAMPED #5); p59-v2 (knob-ON live-ON gate, 2026-08-22) FAILED c46 on both budgets in both runs — copy/parse flat on all 6 legs, the land copy-back residual (85–94% of inflated tails) still breaches under the in-gate storm; the live flip stays vetoed, the p60 tail-storm spec is the blocking item (§4am, gate24 STAMPED #6); p60a (builder writeback pacing) and p60b (build debounce) both landed opt-in and MEASURED OUT 2026-08-22 (§4an/§4ao — pacing cut build-window Dirty −33% but left io.some unchanged and stretched builds +46%; debounce coalesced storms −31% but the real ck→rb gap is 3.8–6.3 s, not the ~2 s the design sized for; the exposure law held on every leg); only p60c (async copy-back, the durability-contract change) remains — owner sign-off required; p61 (`lazy_build`, opt-in) landed 2026-08-22 and the ARMED GATE v3 PASSED c46 in both runs (med 455/534 vs 900, max 652/629 vs 1100; net wall 1010/1048 s — fastest live-ON ever, faster than the stock control; rollbacks flat inside the v1/v2 inflation regime) — the p58 flip criteria's gate leg is satisfied on evidence; the consumer sweep is GREEN 2026-08-22 (§4aq: gate25 armed PASS — the sync mint intact at 6158 ms, manifests 626==626; p27 armed PASS — RDPROBE_OK + regression cell green, zero async builds in either harness log) and owner approval is the only remaining leg (§4ap/§4aq, gate24 STAMPED #7); p62 armed-bundle flip LANDED 2026-08-23 (owner-approved option A: live + lazy_build + capture_dir=/dev/shm/agentvfs-capture default ON adapter-side, daemon serde defaults untouched, + the p62 daemon capacity guard — capture fs < 2× upper ⇒ loud on-device fallback, never a mount failure; the zero-env certification PASSED ×2 — c46 med 453/387, max 468/492, net 914/939 s = the fastest gate24 configuration ever recorded; the p53/p58 veto CLOSED on evidence; §4ar, gate24 STAMPED #8); p63 (2026-08-23) FALSIFIED the residual-drain hazard on the flipped default — a foreign Dirty mass-expire ≤4.5 GiB across the verb ⇒ FLAT (three clean overlaps, 277–347 ms, inside the HOLD band); the p61 1008 ms excursion re-attributes to the stamped bursty host-stall class (caught unaided in drain-4) — and folded the 1 Hz sampler into the gate24 driver (zero-env dogfood PASS, c46 med 424; §4as)
- Branch baseline: `explore` at `4f0ff56`
- Original: revision 4 (2026-08-01), superseding revisions 1–3; first condensed
  revision 2026-08-16; full text of both in git history
- This file keeps decisions, results, and open items. Evidence chains and
  per-phase detail live in `docs/superpowers/specs/` (one dated spec per phase
  through Phase 27) and the gate scripts in `scripts/`. Phases 28–38 were lean
  (no spec) — this file is their design record.

## Decision

AgentVFS is the **writable, branchable, checkpointable layer** inside a Nydus
virtio-fs daemon. Nydus owns cold immutable data and the virtio transport;
AgentVFS owns everything mutable. The target capability is **forking a running
sandbox — memory and filesystem together** — with the filesystem half branching
by reference instead of by copy.

```text
guest  ──virtio-fs──▶  nydusd  ──▶  agentvfs        (mutable, branchable)
                                    ├─ ObjectStore  (writes)
                                    └─ RafsSuper    (immutable base, lazy)
```

Eight decisions (revisions 1–4):

1. **AgentVFS is the writable layer, not a whole filesystem.** RAFS is read-only
   by construction; nydusd fills the writable slot with `PassthroughFs` over a
   host directory. AgentVFS replaces `PassthroughFs`.
2. **Skip `OverlayFs`.** The crate implements
   `fuse_backend_rs::api::filesystem::FileSystem` directly and consumes
   `RafsSuper` as its own base — no second union engine, no second whiteout
   model.
3. **Vendor, don't submodule.** Nydus sources copied into `src/vendor/nydus/`
   with provenance recorded.
4. **Two snapshot tracks, one gate.** Track A (virtio-fs, semantics-first) vs
   Track B (block device, snapshot-first) pursued to a decision point, not
   sequenced. Resolved 2026-07-30: **Track A passed**; Track B was never needed
   and remains only the sanctioned fallback on VMMs that already have virtio-fs.
   (The block shape later returned as a *measured option* — Phases 19, 24–38.)
5. **One daemon.** The crate composes into the vendored nydusd as
   `FsBackendType::AgentVfs`; no separate backend binary. The daemon's API
   socket is the control channel; its vhost-user backend carries the
   device-state override.
6. **Single-file CAS.** One append-only data file plus one append-only metadata
   file per sandbox; branch, fork, and rollback are offset records.
7. **EROFS-over-fscache parked in Phase 9** → analyzed and **not adopted in any
   form** (2026-08-02, `docs/erofs-analysis.md`).
8. **File granularity is the goal; sandbox fork is its delivery vehicle.** For
   Firecracker: Track A — a new virtio-fs frontend device in the VMM — and
   explicitly not Track B. Block-level COW abandons the file-granular claim and
   duplicates AgentENV (overlaybd over ublk, memory snapshots included).

Rejected: exporting an AgentVFS FUSE mount through `virtiofsd`/`PassthroughFs`
— two userspace filesystem layers, proves nothing.

## Research Question and Value Claim

Can a running sandbox be forked — memory and filesystem together — in
milliseconds and near-zero bytes, using a writable AgentVFS layer over an
immutable RAFS base, while that layer also provides file-granular checkpoint,
rollback, and branch semantics at acceptable overhead?

The claim: **fork a running sandbox — memory *and* filesystem — in milliseconds
and near-zero bytes, then checkpoint, branch, and roll back its filesystem at
file granularity, on top of a lazy-loaded immutable base.** Each half is
useless alone: VMM snapshot without CAS branching costs *N* images for *N*
children; CAS branching without VMM snapshot makes every child boot cold and
re-derive its in-memory state. File granularity is the load-bearing adjective —
block COW cannot restore one clobbered file or branch one directory, and that
space is occupied. This combination is what `docs/SpeculativeActions.pdf`
needs — fork, explore, commit or discard.

Primary metrics: time and bytes to fork the *N*th sandbox; physical bytes for
*N* forked vs *N* independent sandboxes; resume-to-first-useful-work vs cold
boot; rollback and checkpoint latency. Latency is a **budget, not a goal**,
measured against **stock nydusd RAFS** (the only overhead this project
controls). Native ext4 + virtio-blk is a reference point, reported and not
competed with.

## Verified Implementation Facts (Phase 0, 2026-07-28; pinned trees)

- **QEMU** (11.0.91 pinned; system 8.2.2 sufficed for everything except
  mapped-ram): `vhost-user-fs.c` implements full migration;
  `SET/CHECK_DEVICE_STATE_FD` exist in `vhost-user.c`; backend support is the
  only gap. Only the internal-migration path is exercised
  (`vuf_is_internal_migration` hardcoded true).
- **Nydus** (`e3190057`): transport, `RafsSuper`, remote/P2P backends,
  `block_device.rs`, `block_uffd.rs` (Firecracker-compatible uffd) all present.
  Absent: DEVICE_STATE support in nydusd; any writable CAS layer.
- **The pinned crates already expose device state** — `vhost 0.15.0` messages
  42/43 + the DEVICE_STATE protocol bit; `vhost-user-backend 0.21.0` defaulted
  `set_device_state_fd`/`check_device_state` (Unsupported). No dependency patch
  required; the work is deciding what to serialize.
- **virtio-fs has no notification queue** (hiprio + N request queues only).
  Host-initiated invalidation is timeout-driven, not push-driven — survivable:
  the guest negotiates AUTO/EXPLICIT_INVAL_DATA and observes host mutations in
  ~2 s under stock 5 s timeouts. Two residuals: attribute and data caches
  expire independently (torn view — Phase 5's atomic-invalidation requirement),
  and mmap'd pages stay stale regardless of timeouts.
- **Spike (Gate 0)**: stock nydusd + QEMU 8.2.2 + RAFS (ubuntu:24.04) boots;
  hardlinks/FIFOs/sockets/symlinks survive RAFS; `user.*` xattr survives
  (answered in Phase 1); host mutation guest-visible in ~2 s with a torn
  attr/data view.
- **Kata**: nydusd integration exists for QEMU/Cloud Hypervisor only (no
  Firecracker); SaveVM rides QMP migrate. Decision: QEMU directly; Kata cleared
  as a deployment target 2026-08-19 — QEMU and Firecracker are included
  directly.
- **AgentENV precedent**: 33k-line Rust reimplementation of the overlaybd LSMT
  format; `SandboxBackend` pause/snapshot/fork with a terminal-vs-recoverable
  capture-error distinction; rootfs via ublk. The model for the crate:
  reimplement the needed format in Rust rather than linking C++.
- **Existing C++ AgentVFS**: 21k src / 13.6k test LOC; high-level libfuse
  adapter; `WorkingTree` flat map. Format gaps — hardlinks, xattrs, special
  files — fixed once, in the Rust port (format v2). Whole-file blobs later
  fixed by chunked writes (Phase 8.5).

## Vendoring Policy (summary)

Copy into `src/vendor/nydus/` (`rafs`, `storage`, `service`, `api`, `utils`,
`upgrade`, `nydusd`); SPDX headers verbatim; provenance recorded in
`src/vendor/nydus/README.md` (upstream `e3190057`, copy date, file list, every
local modification); copy only what is reachable; local changes in marked
blocks (sync checker enforced); `thirdparty/nydus` kept for reference/diffing,
never a build input. Licensing compatible (Apache-2.0 / BSD-3-Clause); NOTICE
attributes the vendored code. `nydus-image` is invoked as an external binary.

## The `agentvfs` Crate

`src/agentvfs/`, Rust, implements `FileSystem` and owns all mutable state:

```rust
pub struct AgentVfs {
    base: Option<Arc<RafsSuper>>,   // immutable lower
    device: Option<BlobDevice>,     // chunk reads for base files
    store: ObjectStore,             // mutable CAS — single-file engine
    tree: RwLock<WorkingTree>,      // COW overlay
    inodes: InodeTable,             // nodeid + generation + refcount (new work)
    handles: HandleTable,
    branch: BranchId,               // one branch per backend process
}
```

Resolution order: WorkingTree delta (tombstones) → WorkingTree base →
RafsSuper. Base reads go through `BlobDevice` (chunking, caching, prefetch,
remote backends). Writes copy up into WorkingTree and land in ObjectStore.

Design constraints: the inode table (nodeid + generation + FORGET refcounting,
rename/unlink of open nodeids, readdirplus reference handout) is new work and
the top risk. The generation counter is runtime state — bumped on mutation,
never stored (a stored field would break dedup or never update). Branch
selection is explicit (cgroup routing is meaningless across a VM boundary).
Timeouts (`entry_timeout`/`attr_timeout`) are set explicitly, never inherited
from nydus's hardcoded 5 s defaults. Language: Rust for this crate only
(vhost-user stack has no C++ equivalent; the backend is the security boundary
parsing guest-controlled FUSE messages); C++ adapters, control plane, and
telemetry stay. Accepted cost — two CAS implementations — mitigated by the
conformance oracle: identical blake3 root hashes from the C++ and Rust
implementations for the same source tree (storage-layout-independent).

## Single-File CAS

One append-only data file plus one append-only metadata file per sandbox — the
shape of RAFS (blob + bootstrap), overlaybd (LSMT), and git packfiles. Commit =
append payloads, fsync, append head record, fsync. Rollback appends a head
record naming an older tree; fork appends one naming the same tree — all O(1).
Crash recovery: length-prefixed checksummed records; data-before-metadata
ordering; valid-up-to is the last complete record. Consequences: dedup needs an
explicit hash → offset index (the same index chunk addressing needs); GC
becomes compaction (rewrite live set, swap — starts offline); Track B gets
easier. Landed Phase 2.5 as `pack_store.rs` behind `enum Backend {Dir, Pack}`
(the "pluggable storage trait" narrowed to an enum). Parked optionality:
exporting a checkpoint as a RAFS image.

## Snapshot: Track A Chosen (2026-07-30)

| | Track A (virtio-fs) | Track B (block) |
|---|---|---|
| Sandbox fork (memory + fs) | required | required |
| File-granular fs branch | yes | no — block-level |
| Guest-visible live rollback | yes (Gate 5) | no — swap the device |
| Snapshot mechanism | 2 trait overrides (landed) | works today |
| Firecracker | new virtio device (landed, 9c) | near-free |

Neither track was allowed to drop sandbox fork; the gate decided which *cost*
to pay. Track A passed Gate 6 and everything after. **Atomicity binds both
tracks**: the memory image and the filesystem checkpoint must name one instant
(quiesce at `agentvfs_runtime_boundary()` → capture both halves → resume). A
skewed pair is worse than a torn tree — it looks like success. Interface shape:
AgentENV's `pause → snapshot → fork`, with terminal-vs-recoverable capture
errors. Gate 6 addition to Phase 0's record: QEMU also requires the
dirty-logging handshake (`LOG_SHMFD` + `VHOST_F_LOG_ALL`), independent of
DEVICE_STATE.

## Research Sequence

All 38 phases complete. One dated spec per phase (≤ 27) in
`docs/superpowers/specs/`; Phases 28–38 lean (no spec) — their entries below
are the design record. Gate scripts in `scripts/`. Final house counts: cargo
434/434, clippy clean, gate9d r4 pin 434. §-references point into
`benchmarks/agent-state/baselines-config.md`.

### Foundation (Phases 0–12, 2026-07-28 → 2026-08-05)

- **Phase 0 — spike** (2026-07-28): three unknowns answered — the stack boots;
  host mutation is guest-visible ~2 s with an attr/data tear; device state is
  reachable with no dependency patch.
- **Phase 1 — vendor Nydus** (2026-07-29): workspace builds; `rafs_smoke.rs`
  proves `RafsSuper` + `BlobDevice` as a library.
- **Phase 2 — core port + format v2** (2026-07-29): ~4.5k LOC; hardlink group
  ids with write-through-group semantics, xattr storage, special-file kinds,
  uid/gid; C++ reads v2; conformance oracles, property tests, fuzz targets.
- **Phase 2.5 — single-file CAS** (2026-07-29): pack engine (records, recovery,
  refs, compaction); 7-case crash matrix; dual-backend root-hash equality.
- **Phase 3 — FileSystem impl, one daemon** (2026-07-29): `vfs.rs` /
  `inode_table.rs`; nodeids never reused; explicit 1 s timeout defaults;
  `FsBackendType::AgentVfs` in vendored nydusd (marked blocks).
- **Phase 4 — boot + durability contract** (2026-07-29): three tiers — Visible
  (flush/release), Durable bytes (guest fsync → pack fsync), Committed
  (checkpoint = serialize + write_ref; SIGTERM/SIGUSR1 triggers) — with
  WRITEBACK_CACHE off.
- **Phase 5 — control plane + live rollback** (2026-07-30): five apisock verbs
  (checkpoint/rollback/branch create/select/status); `swap_tree` rebuild with
  bump-all-live-generations for atomic invalidation.
- **Phase 6 — sandbox fork, Track A** (2026-07-30): save/restore_state carries
  the inode table *verbatim*, generations included — the resumed kernel trusts
  its caches; **layered pack store** (`parent_store` read-only, merged-index
  dedup, child-local refs) — the fork topology; DEVICE_STATE + dirty-logging
  handshake in nydusd. Capture = QMP `stop` → `migrate file:` — one stream
  carries RAM + the AgentVfs blob, so the memory↔fs pairing is structural.
  Honest accounting: children get full private RAM copies (no stock-QEMU COW
  exists); the dedup claim was the filesystem half (RAM-side sharing is 9b).
- **Phase 7 — performance** (2026-07-30): claim side decisive; C1 readdir
  narrowing (4.4–9.0×) realized and **closed the same day** by Phase 7.5
  (prefix-range writable-tree iteration, single-pass `walk_children_inodes`
  replacing the O(n²) `get_child_by_index` loop, by-nodeid readdirplus refs).
- **Phase 8 — Dragonfly + cross-host fork** (2026-07-31): the parent's pack is
  copied inside the capture stop window (append-only, quiescent) and
  transferred as the explicit ref push; children open it as `parent_store`.
  Key finding: dfdaemon v1.4.5 Range requests bypass P2P unless
  `proxy.prefetch: true` — nydusd is a Range-only client, so that flag is what
  makes the base distribute P2P at all.
- **Phase 8.5 — chunked writes** (2026-07-31): blobs > 1 MiB stored as deduped
  1 MiB chunk records plus a manifest keyed by the whole-file hash; streaming
  write path with constant-bounded memory; the logical object model stays
  whole-file (conformance oracle untouched).
- **Phase 9a — CAS-shaped memory snapshots** (2026-07-31): `memsnap split`
  parses the migration stream into deduplicated 4 KiB chunks in `mem.pack` plus
  a per-snapshot manifest (ramblock layout + page→chunk hashes + verbatim
  device tail + paired FS root); `memsnap join` regenerates a valid stream.
  Manifest v2 (bitmap + non-zero hashes) shrinks the per-snapshot manifest
  4.33 MB → ~1.3 MB.
- **Phase 9.5 — cross-host memory fetch** (2026-07-31): immutable per-snapshot
  export artifact (mman ‖ mtail ‖ distinct non-zero chunk records); the target
  range-fetches only the records its mem.pack lacks, each frame + checksum +
  re-hash verified. Live-`meta.log` died at the gate (dfdaemon completed tasks
  are immutable) — hence immutable artifacts.
- **Phase 9b — uffd-served memory restore (runtime COW)** (2026-08-01):
  children boot from a page-light stream (`join --light`, `-incoming defer`);
  a per-child `memsnap serve` (the child QEMU's parent — Yama) injects a uffd
  MISSING registration via ptrace (CRIU compel-style), then serves every guest
  fault from the CAS image. The QEMU-postcopy alternative died on the vhost
  PAGEFAULT veto and the rust-vmm mem-table echo gap. Clean-page sharing is
  architecturally impossible with vhost-user + stock QEMU — realized instead
  as "1× in the store + Σ(per-child touched) resident".
- **Phase 9.7 — cross-host serve** (2026-08-01): 9b × 9.5 — fault-driven fetch:
  pre-warm manifest + tail, then each local miss fetches the coalesced missing
  run (window 32 = 129 KiB), verifies, adopts, serves; bounded retry then loud
  serve death; content never fabricated. Finding: dfdaemon skips the scheduler
  for ≤ 4 MiB ranges (MIN_PIECE_LENGTH), so fault-granular batches go
  back-to-source.
- **Phase 9c — Firecracker, Track A device** (2026-08-02): in-tree virtio-fs
  frontend device (Firecracker fork, branch `virtio-fs-device`); DEVICE_STATE
  snapshot support; the vendored nydusd backend unchanged; stock guest images
  intact (the fork is host-side only). Firecracker restores memory over
  userfaultfd natively — the sanctioned hook 9b faked with ptrace on QEMU.
- **Phase 9d — FC memory CAS + native uffd COW** (2026-08-02): Full-snapshot
  split; lazy restore via FC's cooperative uffd registration (lands inside
  SET_MEM_TABLE during snapshot/load). Load-bearing hazard arm: with
  registration unset, the unregistered-mapper hazard is real on both VMMs —
  FC: the backend's restore-time ring access zero-instantiates the avail-ring
  page, destroying `used_event` (total device death); QEMU: content corruption
  (pre-snapshot write buffer reads back zeros). Both exact with the
  VMM-agnostic marked block set.
- **Phase 9e — FC cross-host serve** (2026-08-02): `memsnap serve
  --firecracker --fetch` — no serve-loop change; the FC serve already resolved
  chunks through the `ChunkSource` indirection.
- **Phase 10 — speculative-chess on real VM fork** (2026-08-02): speculative
  candidates moved from cgroup subprocesses to forked Firecracker microVMs over
  the 9d machinery, with a deterministic engine shared host↔guest so the only
  variable is the fork mechanism. Merge is M3 file-apply over vsock — the spike
  proved nydusd's pack store has no cross-store merge at all.
- **Phase 11 — memsnap latency** (2026-08-04): capture stays frozen
  (pre-copy/live capture rejected — it would move the fs-commit pairing onto a
  sliding dirty-round window). Landed: exec:-streamed split; parallel per-page
  hashing; mapped-ram format (synthetic conformance; live arm dormant on host
  QEMU 8.2.2); thint touched-set prefetch; fault readahead.
- **Phase 12 — fork-window latency** (2026-08-05): **T1** mapped-ram live on
  the vendored QEMU 11.0.91 (`QEMU_BIN` override; the 9a/9b flow re-run on it
  as regression). **T2** big-run prefetch: artifact-order missing runs
  floored/padded to > 4 MiB spans ride the scheduler (the 9.7 MIN_PIECE_LENGTH
  finding closed). **T3** warm pools: one-shot slots (drain and respawn — uffd
  registrations are per-mm; FC can't re-load). Follow-up: `ChunkSource` is
  `&self` with internal synchronization — plan under the state lock → network
  GET unlocked → adopt+commit under the lock, with a condvar in-flight registry
  (the Gate-12 head-of-line is gone).

### Closing the fs-arm residual (Phases 13–23, 2026-08-13 → 2026-08-16)

The baselines left a ~3.3× step-time residual vs the agentenv/null frame;
this campaign attributes it piece by piece and spends the levers that pay.

- **Phase 13 — virtio-fs DAX window** (2026-08-14, gate13 14/14): a
  shared-memory DAX window on the FC fork's virtio-fs device (memfd + own KVM
  memslot, outside the RAM image), generic vhost-user SHMEM_MAP/UNMAP,
  per-inode DAX on base regular files, daemon-side chunk→blob-offset map with
  content oracle, mapping-registry re-map at restore. Three findings: (1)
  upstream fuse_dax deadlocks on inode eviction inside the virtio-fs
  completion worker (unfixed upstream) → we ship `benchmarks/agent-state/
  kernel-dax/` (6.17.13 + async-removemapping patch), default for DAX runs; (2) a copy-up flipping a
  marked file under a guest-cached S_DAX inode ENOSYSes all later reads →
  `copy_up` declines mutations of marked files (fail-fast EACCES), with
  `dax_prefixes`/`dax_exclude_prefixes` scoping the mark to read-hot trees;
  (3) restore needed the GPA re-allocation skip + spawn-before-send fix. A/B
  (§4g): steps neutral warm; interpreter startup −11%; baseline store −13.7%
  (marked page cache never enters the RAM image). The cold-boot follow-up
  **refuted the latency premise for a local backend**: DAX's delivered value
  is store elision + interpreter start, NOT step latency; the record matrix
  stays non-DAX.
- **Phase 14 — rename-stable identity** (2026-08-14): overlay identity is a
  minted inode id (AVAT tag 4, `derive_inode_id(content, creation_path)`)
  instead of the path; rename does ZERO identity-table work; publishers run
  WT-publish + identity-table transitions in one identity-lock section;
  `link()` propagates the source id (group join O(1)). Mount-time migration
  mints wholesale (`format` marker); fork StateBlob v1→v2. Two suite-caught
  bugs fixed (tombstone-counting re-probe livelock; base nodes under
  synthesized virtual dirs). Follow-up 2026-08-15: same-kind
  same-path-after-rename collision closed — salt-on-live-collision mint probe
  at all 7 runtime mint sites.
- **Phase 15 — multi-queue serving** (2026-08-14, gate15 8/8; perf premise
  REFUTED, default stays 1): `--request-queues N` end-to-end (nydusd + FC);
  the serve path rebuilt for real concurrency (direct `VhostUserBackend` impl —
  the crate's RwLock shim was a hidden second serializer; quiesce-flag drain +
  vring-guard rendezvous). Correctness all green (rename-exchange storm,
  migrate-mid-dig at N=4), but the latency claim failed measurement twice:
  synthetic parallel metadata 1.25× SLOWER at N=4; the real dig neutral at
  N=2. The knob stays for saturated-worker shapes.
- **Phase 16 — residual attribution dig** (2026-08-14, gate16 17/17):
  permanent off-by-default census (`AGENTVFS_CENSUS_DIR`): per-opcode
  count+serve-time timers on all 32 FileSystem methods, uffd fault/fill
  counters, 250 ms JSONL sampler, in-band step markers (setxattr on the mount
  root). Measured: the pytest step costs **157k FUSE ops** (lookup 25% /
  flush 14% / getattr 12%); Σ daemon serve ≈ 46% of the gap vs the null-parity
  frame, fsync + opendir ≈ 60% of serve time; **ZERO uffd faults on every
  exec step** — the mm suspect is dead in-window. The residual is op count ×
  per-op cost: ~half in-daemon, ~half vhost-user transport + guest kernel.
- **Phase 17 — targeted reducers: fsync + opendir** (2026-08-15, gate17
  22/22): the F1 tmpfs cell was decisive — the fsync share is host durability
  I/O end-to-end (388 ops → 5 ms on tmpfs vs 2.3–5.5 s on disk). 17-F2
  deferred Tier 2 group commit landed opt-in (`AGENTVFS_DEFER_FSYNC_MS`,
  owner-approved contract edit): fsync serve 2.6–3.2 s → 4–10 ms/step on a
  DISK store; pytest medians 20.1 → 17.1 s. 17-O opendir cache perf-refuted
  on the real dig (65% hit rate vs the −70% bar) — opt-in, default off. 17-A
  attrs memo unconditional (−67% probe_attrs). Stacked (§4k): pytest step
  20.07 → 16.20 s, Σserve 5.80 → 2.22 s, residual 2.19× vs agentenv;
  in-daemon serve now 12.7% of step wall — **the daemon-serve lever is
  exhausted; the residual is op count (153k/step) × the transport +
  guest-kernel per-op half**. Companion fix: a proptest-exposed ZERO_HASH
  inode-id collision, closed via kind-tagged derivations.
- **Phase 18 — guest-side cache TTL cell** (2026-08-15; §4l): decisive MISS,
  lever perf-refuted. TTL 300 s vs 1 s: ops −1.6% vs the −25% bar, wall −2.4%
  (noise). The 153k ops/step are FIRST-TOUCH-dominated — the guest caches have
  almost no re-access to absorb at any TTL. Default stays 1.0 s.
- **Phase 19 — block-hybrid comparison arm** (2026-08-15; §4m): reopened the
  recorded Track-B non-goal as a MEASURED OPTION — every fs-side lever was
  measured out, and the 2.19× residual is first-touch op volume × per-op
  transport, the cost class only a block transport removes. The image is a
  PER-CHECKPOINT DERIVED ARTIFACT (CAS stays source of truth). S0: full ext4
  build 3.6 s warm vs the 10 s kill bar. S1: image content-identical to the
  virtio-fs serve (sole delta /lost+found). S2: **pytest step 7.01 vs 17.33 s
  median (−60%)** — under the ≤10 s bar and AT the agentenv/null parity frame.
  **PARKED 2026-08-15 by owner decision** as the recorded comparison point;
  **REVISITED 2026-08-17 on owner product need** → Phase 24.
- **Phase 20 — CAS seekable compression** (2026-08-15/16; §4n): zstd-3/lz4
  small independently addressable units; identity stays plaintext-keyed;
  opt-in `version "3\n"` stores, default off. S0 ratios: fs −57.4% (zstd-3,
  128 KiB units), mem −92.0% (4 KiB units). S1 ships gated-off: step +2.2%
  (inside §4f); store −74%/checkpoint on real dig RAM. F1 hasher-thread lz4
  for mem: c1 dump 5.4 vs 10.4 s — 2× faster than uncompressed. F2 artifact-v2
  (verbatim c-records + lengths table) carries the ratio onto the wire. F3's
  write-heavy dig caught the first decode-path cost → F4 decoded-chunk cache.
  S2 fabric re-run: gate9.5 wire −25.6% cold / −39.8% warm; gate9e cold-fetch
  −50.1% — SHIP, both bars. Verdict: no regression surviving §4f against
  −61%/−74% store bytes and −15 s/run verb walls.
- **Phase 21 — writable DAX** (2026-08-16, gate21 16/16): the mark never
  lapses across copy-up; copy-up materializes a per-inode scratch file
  (`<store>/dax-scratch/`, fsync'd, wiped at mount) that all later mappings
  target (READ→RO, WRITE→RW); WRITE setupmapping accepted iff scratch-backed,
  else the loud EACCES stays. Dirty tracking conservative whole-file; commit
  ingests dirty scratches through the existing chunk funnel; save_state
  force-ingests + commits when anything is dirty (fork captures window content
  exactly); rollback re-materializes scratches in place under the swap_tree
  barrier. Costs: commit +23–31 ms per 1 MiB dirty; free when no marked file
  is written.
- **Phase 22 — exact DAX-window dirty tracking** (2026-08-16, gate22 10/10):
  the KVM dirty bitmap on the window memslot (GET `/vm/dax-window-dirty`,
  fetch-and-clear) — soft-dirty/pagemap never see KVM guest writes (EPT-side
  dirty bits), so the bitmap is the only correct source. Closes the re-dirty
  gap and grant-only whole-file ingest; a mid-pass ingest error re-arms every
  live-write scratch (evidence re-created, not lost). Window-slot dirty
  logging costs nothing measurable.
- **Phase 23 — ranged CAS ingestion, v4 identity** (2026-08-16, gate23 22/22;
  owner call on the Phase 22 deferral): the tree names chunked content by the
  MANIFEST-BODY hash (`bman` tag over the existing body layout) instead of the
  whole-file stream hash — the hazmat subtree-CV escape refuted on paper (the
  12-byte `"blob"‖le64` prefix leaves every 1 MiB chunk boundary at input
  offset ≡ 12 (mod 1024), so no stored chunk value is a subtree CV of the
  prefixed stream). Store versions `"4\n"`/`"5\n"` (`AGENTVFS_STORE_V4`; old
  binaries fail closed). The splice re-hashes only bitmap-dirty chunks and
  reuses the rest from the copy_up-minted predecessor manifest. Two
  gate-caught bugs fixed (2 MiB fault granules broke the one-live-mapping
  precondition — attribute now returns file-offset spans; save_state's dirty
  fetch deadlocked against snapshot/create and then missed bitmap-only dirt —
  save_state now never fetches; a vhost-user-channel dirty query is the
  recorded unfunded escape). A/B: 9–10 ms vs 104–111 ms whole-file — SHIP.

### The block arm (Phases 24–38, 2026-08-17 → 2026-08-18)

The Phase 19 comparison point, funded on owner product need: keep CAS as the
source of truth, but serve the guest an overlay-root pair (RO base image +
small RW upper, both virtio-blk) so first-touch traffic gets in-guest page
cache and block transport. Phases 28–38 are lean; these entries are their
design record.

- **Phase 24 — block-hybrid semantic option** (2026-08-17; spec + feasibility
  spikes ALL PASS): overlay root; state triple per checkpoint = (RAM snap, CAS
  root, sparse upper copy); host-side debugfs state-merge harvest into the
  working tree at checkpoint (VM paused); image generations advance only at VM
  boundaries (symlink repoint at boot/restore/fork). S-a: three-way harvest
  oracle byte-identical over 68,348 entries + metadata sidecar exact
  (whiteouts, opaque dirs, hardlinks, xattrs, chown). S-b: full snapshot with
  drives 601 ms, load 10 ms. S-c: full build through the real CAS read path
  6.8 s cold / 4.9 s warm (10 s kill bar). Recorded findings: lower-dir rename
  is EXDEV on the stock guest kernel (CONFIG_OVERLAY_FS_REDIRECT_DIR unset);
  the merged overlayfs VIEW truncates mtimes to ms; debugfs rdump loses
  symlink mtimes + hardlink groups (`p24-rdump-fix.py` restores both
  unprivileged).
- **Phase 25 — block-hybrid implementation** (2026-08-17): `agentvfs.block`
  config (default off); debugfs upper harvest into CAS at checkpoint
  (fs-arm-parity normalized roots); async content-keyed image builder +
  `ensure_image` verb; `AGENTVFS_FC_BLOCK=1` adapter (symlink-bound drives,
  state-triple uppers, overlay initrd).
- **Phase 26 — comparison gate** (2026-08-17, gate24 6/6): wired block pytest
  step 7.07 s vs fs-best 17.30 s (the S2 bar survives wiring); trees matched
  normalized ×3 both digs; WR copy step 1.5–2.2 s vs 18.9–19.8 s (~10× on
  write-heavy); rollback 275 vs 393 ms; forks 4/4 ×2 both arms. Corrections
  recorded: the physical-stability rule + sync-point checkpoints.
- **Phase 27 — REDIRECT_DIR + cross-host child** (2026-08-17): owner call —
  `vmlinuz-dax` builds CONFIG_OVERLAY_FS_REDIRECT_DIR=y (stock-kernel block
  boots fail loud); p27 PASS (lower-dir rename OK + rename-back; harvest
  refuses `trusted.overlay.redirect` LOUDLY — reconstruction priced,
  unfunded). gate25 PASS: the child mints image@R from a fetched store copy +
  the pack — cold mint 6.7 s, reconstruction root byte-exact; fetch priced
  2.82 GB full store (≈39 MB fs-only).
- **Phase 28 — redirect reconstruction + inverse harvest + warm fabric**
  (2026-08-17, lean): harvest reconstructs lower-dir renames as CAS renames
  (delta move + base-prefix anchor, prefix-mapped whiteouts, loud on
  unresolvable); `upper_restore` = file-granular restore into OFFLINE uppers.
  p29 warm cross-host fork PASS + blackout control (the RAM token crosses only
  as mem.pack CAS chunks, load 23 ms, resume-to-proof ~1 s). gate24
  re-baselined run5 PASS 6/6 on vmlinuz-dax + refreshed fixture.
- **Phase 29 — tail-extract + wired restore + in-place rollback**
  (2026-08-18, lean): `memsnap extract-tail` makes the child's vmstate
  pure-CAS end to end (regenerates from the fetched store's mtail);
  `restore_path` verb WIRED (POST `block/restore_path` → BlockShared builder
  view). p30 caught the journal bug: debugfs does not replay jbd2, so a
  killed VM's needs_recovery upper let the next kernel mount replay the stale
  journal OVER the restore's edits — `e2fsck -fy` now runs first.
  `tree_delta.rs` + `rollback{include_delta}` = the in-place live rollback:
  the CAS swap carries a replay manifest computed IN MEMORY (pre/post-swap
  visible maps — no extra store walk) and the GUEST replays ops through its
  own overlay (cp -a/rm/ln -s off the RO control plane — kernel-coherent, zero
  host ext4 surgery). p31 PASS: 164 ms total vs the 271 ms VM-restore
  envelope; R3 == R1 with tree_delta ∅ both ways. DAX page-cache census
  priced: marked content 0.0 MiB in the guest RAM image vs 38.3 MiB non-DAX.
- **Phase 30 — xattr-lossless manifest + in-place option, priced**
  (2026-08-18, lean): the manifest is lossless (xattr sets compared
  identity-free; the guest's sxattr sync sets exactly the op's set AND removes
  leftovers). `AGENTVFS_FC_ROLLBACK=inplace` ships as an adapter option
  (pause → CAS rollback include_delta → resume → RBCHUNK'd manifest → driver
  apply through the live mount): fs arm 31/35/31 ms (Gate-5 class — no replay
  needed); block arm correct end-to-end but priced at 460/488/1875 ms —
  RESTORE STAYS DEFAULT for this shape (tail pre-checkpoint ~400–460 ms flat:
  the block arm's CAS lags the upper and must materialize what the restore
  path discards for free; apply 3.3 ms/op × 424 ops — a batched fetch verb is
  the recorded optimization). Cells caught three real bugs: rollback missing
  from the asblocksync sync-point; the delta engine's base-blindness
  (base-covered paths emitted delete instead of base-restore — the engine now
  probes the base per before-only path, tombstones kept in overlay_map); the
  tty ~4095 B line cap (manifest RBCHUNK-chunked).
- **Phase 31 — block-arm image GC** (2026-08-18, lean): POST
  `block/gc_images {keep:[hex]}` → BlockShared sweep. Images are all DERIVED
  (CAS is the truth; a swept image rebuilds via `ensure_image` ≤ 7 s; the
  sweep never touches store objects, so rollback to a swept generation pays
  only a rebuild). Keep set = live ref heads ∪ caller keep (the lineage birth
  anchor — the physical-stability rule); only positively-identified
  content-keyed names are candidates; report at st_blocks×512 (sparse-real
  footprint).
- **Phase 32 — RAM-free checkpoints + apply priced** (2026-08-18, lean):
  `AGENTVFS_FC_CKPT=fs` (gated on ROLLBACK=inplace — a pure-inplace lineage)
  captures ONLY the fs commit per checkpoint (the verb is now
  flush_all_dirty-first to match DEVICE_STATE ordering), skipping
  snapshot/create + the memsnap split; the state triple collapses to the CAS
  root; serve/uffd-restore/fork refuse a RAM-less label loudly. fs-arm
  checkpoints 24/21/35 ms (vs 338–781 ms RAM-inclusive, ~10–30×); block-arm
  204/379/395 ms (harvest-bound; the 9–12 s RAM half gone). Apply priced:
  per-file-content-fetch-bound (~3 ms/op through the RO control plane; the
  ~375 KB/s serial FIFO can't carry bulk content) — a batched fetch verb is
  the real lever; designed, deferred.
- **Phase 33 — batched-fetch rollback pack** (2026-08-18, lean):
  `rollback_with_delta` assembles every content op's bytes + restore metadata
  host-locally into ONE in-memory pack served SYNTHETICALLY at
  `/.agentvfs-rbpack` (assembly failure withdraws the pack + propagates); the
  guest reads one stream and applies locally. Nine diagnostic digs
  root-caused the EIO: the fuse-backend-rs Vfs ROUTER's `convert_inode`
  rejects any backend inode > VFS_MAX_INO (2⁴⁰−1) → RB_PACK_INO = (1<<40)−1.
  Result: 553/533/1675 ms vs pre-pack 460/488/1875 — only ~11%: the fetch was
  ~0.4 ms/op of the ~3 ms/op — the apply is guest-syscall-bound, so restore
  stays block default.
- **Phase 34 — freeze-point verbs + apply-helper verdict** (2026-08-18,
  lean): the Phase 33 rerun CAUGHT a latent nondeterministic harvest
  corruption — the harvest (host debugfs on the paused upper) reads jbd2 home
  blocks, and the asblocksync `os.sync()` COMMITS but never CHECKPOINTS the
  journal, so with constant appenders the image is seconds-stale in patches
  (run1 crashed 19/26; rerun2's c1 delta silently DELETED three live files).
  Fix: the sync point is now a FREEZE point — the driver FIFREEZEs the upper
  sb before checkpoint/fork/rollback ATVERBs and thaws on the GO (ext4_freeze
  → jbd2_journal_flush ⇒ home blocks == fs state by construction). Verified
  8/8 clean reset digs: dead_slots=0, harvest counts deterministic, freeze
  ~0–70 ms/verb. The compiled-`rbapply` helper lever landed and was MEASURED
  OUT (10–19 ms guest-side vs python's 11–17 ms — the "~3 ms/op python" was
  the serial transport window, never the apply); refuted, kept opt-out
  (`AGENTVFS_FC_RBAPPLY=0`).
- **Phase 35 — manifest-over-pack, pack v2** (2026-08-18, lean): the biggest
  remaining leg was the manifest's serial transport (~1.1 s at 424 ops). v2
  wire: `"RBPK"` magic + version + the op-order section (kind+path per op,
  deletes included, apply order) ahead of the v1 content entries; the RBCHUNK
  serial channel dies; the driver synthesizes its op list from the pack (v1
  parse kept for older daemons); rbapply drives from the op section. Measured
  ×3: ZERO RBCHUNK lines; apply_us 1159–1259 → **50–51 ms FLAT**; block
  in-place rollback 464–498 ms — at the restore envelope's upper edge. The
  tail harvest (~410 ms) is ~85% of the wall and THE remaining lever.
- **Phase 36 — incremental harvest + sparse-extent copy** (2026-08-18, lean):
  `sparse_copy` rides SEEK_DATA/SEEK_HOLE (the 512 MB upper is ~15–30%
  allocated; copy 144–167 → 9–52 ms), and the harvest got an incremental
  baseline — per-inode change key (i_generation, nlink, size, mtime s+ns,
  ctime s+ns; ctime-ns load-bearing since utimens rewinds mtime) +
  content-hash reuse, consulted only when the live upper's host (dev,ino) AND
  fs UUID match, dropped on any failure. Measured ×3: tails 395–430 →
  208–332 ms; block in-place rollback 464–498 → **279–407 ms — AT/UNDER the
  restore envelope's 271 ms floor** before counting the restore's RAM scaling:
  the restore-vs-in-place default FLIPS on this shape (in-place wins on wall
  AND keeps process continuity). The ls/stat walk stays O(n) — per-inode fresh
  keys are the correctness floor.
- **Phase 37 — in-place default flip + gate24 re-baseline** (2026-08-18,
  lean): the adapter's `_rollback_inplace_enabled()` defaults TRUE on the
  block arm (`AGENTVFS_FC_ROLLBACK=restore` opts out; the fs arm keeps the
  restore default). Verified by a no-env block reset dig (26/26, 0 rc,
  rollbacks 380/296/274 ms with RAM-bearing checkpoints — the Diff split
  ~7.6–7.9 s post-verb is the fork-capable lineage's price; CKPT=fs stays the
  pure-inplace fast path). gate24 re-baselined on the post-freeze capture path
  (PASS 6/6; fixtures re-baked first — they still had pre-freeze drivers):
  block pytest-step median 7.09 s vs fs-best 17.44 s; WR step 1.7–2.0 s vs
  18.7–19.7 s; block in-place rollback median 321 ms vs fs restore 394 ms
  (walls 107.5 vs 121.7 s); forks 4.7/16.1 s vs 4.9/29.1 s. Ticker probes went
  mode-conditional: the in-place GO carries `lin:inplaceN` on EVERY rollback
  (a VM restore rewinds the driver's memory and re-pins the flag from the GO
  it wakes to); `expect_inplace survived|orphaned` recorded (survived: the
  pre-ticker lives, log rewound to the checkpoint prefix, seq dropped — the
  skip past the prefix IS the continuity signature; orphaned: the post-ticker
  lives but its log was deleted).
- **Phase 38 — fs-arm in-place swap continuity** (2026-08-18, lean): the p32
  spike (`scripts/spike/p32-fs-inplace-continuity.sh` + `p32probe.c`) rode
  live probes through TWO in-place swaps (mmap×4, cwd-sit, chroot'd exec-loop,
  a served-binary ticker) and named the classes: the mass generation bump's
  invalidation STORM was the systematic killer (dead tickers, getcwd ENOENT,
  exec SIGBUS); the deleted-mmap fallback_blob was already correct. The fix =
  the Phase 5 spec's documented precise refinement: `swap_tree` split into
  swap_rebuild + policy — `rollback()`/`branch_select()` keep the conservative
  bump-all (dead guests), `rollback_with_delta` bumps exactly the delta's
  paths (the changed set the block arm's apply already trusts byte-exactly) —
  PLUS the swap-orphan sweep: overlay-backed nodes whose paths leave the new
  tree were live FOREVER (mark_deleted rides guest unlinks only) — now swept
  deleted-and-draining (DAX-scratch excluded — the Phase 21 machinery owns
  those). Measured: fs-arm in-place digs ×3 = 26/26, 0 rc, ticker probes
  18/18 (pre-fix 5/6 dead per dig), walls 35–48 ms (same class); block-arm
  regression clean. Recorded then: rewound-log NUL holes — CLOSED by Phase
  39 the next day (the shrink window's collapse + flush reconstruction; the
  same probe named a second, wholesale-resurrection class — the structural
  residual recorded there).
- **Phase 39 — stale-write shrink window; the rewound-log NUL hole closed;
  gate9d d4 clean legs aligned** (2026-08-19, lean): the p40 spike
  (`scripts/spike/p40-stale-write-hole.sh` + `p40probe.c`, three ticker
  shapes) reproduced the Phase-38-recorded hole and named the delivery
  mechanism precisely — with a WRITEBACK_CACHE mount the guest flushes
  dirty pages WHOLE. Per-tick writers (bash `>>`, the dig's production log
  shape, and open+`lseek(SEEK_END)` alike) invalidate the page at each
  open (no KEEP_CACHE), land the tick at the STALE cached i_size in a
  fresh page, and flush `(offset 0, len = stale i_size)`: the payload is
  the rewound prefix + a ZERO RUN (the page's sparse middle) + the new
  ticks — the hole arrives INSIDE the payload, with no past-end offset to
  collapse (WTRACE on the daemon's write path, out/p40-bashdiag-6: every
  tick = `off=0, size=stale_i_size`). A kept-open fd (no per-tick open →
  no invalidation) instead flushes its full STALE page: all pre-rollback
  content silently RESURRECTS over the rewound tree — rollback defeated,
  not holed (the fpos witness: seed + all 41 ticks survive both swaps;
  fs-arm-side unfixable without a notify channel — guest dirty pages are
  unreachable — the block arm's guest-side apply is the structural
  answer). The fix, TWO arms behind the per-node shrink window
  (`swap_rebuild` snapshots live regular-file sizes pre-rebuild; armed on
  every shrink): (a) past-end collapse — a write offset
  beyond the staged end derives from pre-swap guest state, never from
  sparse intent (the direct-write path; generalizes the O_APPEND
  collapse); (b) stale-view flush reconstruction — a full-file flush whose
  first rewound-size bytes match the stage's rewound prefix (the lineage
  check, 64 KiB cap) is a stale VIEW: strip the zero run, land the nonzero
  suffix contiguously; idempotent (the guest's view only grows), all-zero
  suffix dropped free (zeros are a hole's content), prefix-mismatch stays
  positional, the fpos class untouched (its suffix starts nonzero AT the
  prefix — nothing to strip). Inside-length writes stay positional (the
  writeback idempotency contract). **The window closes ONLY on its
  backstop deadline (2× max(entry, attr) + 250 ms — sized past the guest's
  worst-case revalidation at entry_timeout + one use interval, ~1.5 s on
  the 0.5 s dig ticker; slower writers are the envelope's recorded outer
  edge) — never on evidence: an earlier evidence-close design (LOOKUP /
  GETATTR reply = revalidated) was REFUTED by the dig's tagged trace
  (WEVICT via=getattr — the driver's own post-GO stat — fired and the
  ticker's next write still arrived at the stale offset; a reply reaching
  the guest is not proof the guest applied it).** The recorded ambiguity
  price: a DELIBERATE rewrite carrying real zeros past the prefix of a
  just-shrunk file inside the window gets them stripped (Gate-5-envelope
  class — bounded, named).
  **The read side, separated by the dig (out/p40-nuldiag-dig + a WTRACE
  daemon build): at the rollback instant the guest's i_size is still
  STALE, and the kernel zero-pads a read up to it — a transient NUL VIEW
  (the Gate-5 staleness envelope on the read side), never a daemon-side
  hole: st_size 65 → 8 (the reconstructed size) one second later, the
  ticker's own post-revalidation flushes small and contiguous. The dig's
  tickers self-heal two ways — a busy guest drains the log's node pre-swap
  (rewound=None on the trace: the post-swap re-LOOKUP re-mints at the true
  size), a surviving node arms the window and the reconstruction carries
  it (the spike's quiet-guest case). The dig probe's byte scan therefore
  CONVERGES past the attr window (the atomicity probe's 1.2 s re-check
  shape): only NULs that persist are failures.**
  Measured: pre-fix demos ×2 (seek log's first NUL EXACTLY at the rewound
  end: 118 B = 5 B seed + 71 NUL + 14 post-swap ticks; bash log "0\n" +
  zeros + ticks); post-fix p40 3/3 PASS — seek AND bash byte-contiguous
  across two swaps, the fpos boundary pinned; unit cells ×7 (both arms,
  expiry, per-file precision, all-zero/real suffix, prefix-mismatch —
  444/444 + clippy); fs-arm in-place reset digs ×3
  26/26, tickers 18/18 with the driver's NEW convergence-checked byte scan
  (its un-converged first form fired on the transient view — probe gap
  closed, calibration corrected); block-arm regression dig 26/26.
  gate9d rider: the d4_*_unset clean legs on kernel 7.0 (the guest's
  uffd-served first touch wins the populate race) aligned to the FINDING
  contract — recorded, not forced; 2× 43/43 incl. the FC finding-clean leg
  observed passing in situ (the QEMU clean leg stays rare; its branch is
  the same shape).
- **Phase 40 — open-fd witness: the rollback verb NAMES the resurrection
  vectors** (2026-08-19, lean): the Phase 39 recorded residual has no
  honest fs-arm-side FIX — the notify channel does not exist, writeback-off
  narrows without closing (MAP_SHARED still leaks), a guest drain is the
  block arm's shape, and stale-write fencing needs the guest's dirty set,
  which is fs-arm-invisible — but the RISK SET is enumerable, so the silent
  defeat becomes a loud one. `rollback_with_delta` now walks the post-swap
  handle table under the same control hold and returns
  `delta.open_rewound`: every file with a WRITABLE handle riding the swap
  (path, daemon fds, `rewound` flag — set when the file is itself in the
  delta, i.e. the re-flush lands over REWOUND content); the plain
  `rollback`/`branch_select` clear it. The definition took two
  miscalibrations to land, both caught by spike-first evidence: (1)
  intersecting with the delta missed the fpos boundary class ENTIRELY —
  its ticks are guest-dirty, never staged, so the file is NOT in the
  delta, which is exactly why it resurrects (live trace,
  AGENTVFS_DEBUG_WITNESS: the handle table held h=8 writable
  /p40/fpos.log with `hit=false` against `changed={seek,bash}`); (2)
  asserting seek.log in the witness misread the guest's open pattern —
  the seek ticker is per-tick open/close, so its fd legitimately does not
  exist at the rollback instant (~0.2% mid-tick coincidence, reported not
  gated). Final shape: ALL writable handles, `rewound`-flagged; read-only
  handles excluded. Measured: unit cells ×2 (writable/read-only/
  unchanged/release/clear matrix + the p40 subdir-append shape); p40
  spike PASS — both rollbacks name `/p40/fpos.log fds=[8] rewound=false`
  and correctly omit seek.log, seek+bash byte-contiguous across both
  swaps; the witness enumerates RISK, the guest's dirty content stays
  invisible, and the block arm's guest-side apply remains the structural
  answer for stateful files. The dig flow carries it too (2026-08-19):
  `adapters_fc._rollback_inplace` records `open_rewound`/`open_rewound_n`
  into `verbs-detail.jsonl` (host-side, no fixture re-bake); the
  fs-inplace validation dig passed 26/26 with rc-unexpected 0 and all
  three rollbacks witnessing n=0 — empty is the CORRECT evidence for the
  dig's per-tick open/close tickers (the p40 seek/bash class), the
  channel proven by the p40 spike's non-empty case.

## Decision Gates — Results

Every gate: budgets frozen before the run, never retconned; 3 consecutive runs
+ 1 independent verification unless noted; miscalibrations stamped as-is.
Scripts in `scripts/`.

- **Gate 0 — spike. PASSED 2026-07-28.** Guest boots on stock nydusd over
  vhost-user-fs-pci; host-side mutation guest-visible in ~2 s.
- **Gate 1 — conformance. PASSED 2026-07-29.** Rust and C++ cores agree on
  root hashes across the `cas-digest` oracles; the pack backend conforms
  (tree hashes are storage-layout-independent).
- **Gate 2 — read path. PASSED 2026-07-29, 11/11.** RAFS base through the
  layer: 3,457-entry listing, hardlinks, symlinks, FIFO/unix types, loader
  exec, sha256 equality with host originals, `user.*` xattr, mutation smoke.
- **Gate 3 — boot. PASSED 2026-07-29, 18/18.** Guest root *is* the layer
  (switch_root); all 10 pseudo-fs mounts land; boot-to-first-command
  1689–1799 ms.
- **Gate 4 — mutation + durability. PASSED 2026-07-29.** 7 rungs + checkpoint
  (metadata burst, executable replacement, 1,027-entry archive, build mix,
  sqlite 10k rows, 512 MiB large file, sparse-beyond-1 GiB EFBIG by design,
  random writes sha256-verified) + 6-row durability matrix matching the
  three-tier contract (kill -9 under load → last checkpoint; fsync ≠
  checkpoint demonstrated via orphan list; SIGTERM → checkpoint; SIGUSR1
  boundary exact). Stamped: 512 MiB staged-write VmHWM 2.66 GB → fixed in
  Phase 8.5.
- **Gate 5 — live rollback. PASSED 2026-07-30, 12 checks.** API checkpoint ==
  SIGUSR1 root; zero MIXED observations past the envelope; staleness envelope
  ~1.01–1.03 s at 1.0 s timeouts (bound 3.0 s); rollback op 9–11 ms; final
  state atomic; apisock owner-only. Recorded narrowings: within the cache
  window an open()+read can observe new content behind old size (converges at
  expiry, never past the envelope); a fd pinned across rollback fails clean
  EIO; mapped pages stay stale — claim stands as **rollback visible to new
  opens within the envelope; re-exec/remap required for running binaries and
  mapped files.** Zero-timeout cost: the find+head workload runs ~2.2×.
- **Gate 6 — sandbox fork. PASSED 2026-07-30 (Track A), 8 checks.** N=4:
  capture 927–945 ms; fork latency (stop → last child verified) 1713–1748 ms;
  per-child resume-to-first-useful-work 304–371 ms vs ~1.7 s cold boot (~5×);
  memory↔filesystem consistency in all 5 instances; branch isolation;
  child-failure isolation; physical bytes 3.7× below N independent sandboxes
  (child packs ≈ 1/38 of the parent store). Snapshot = full 512 MiB RAM copy
  (recorded stock-QEMU limitation).
- **Gate 7 — performance. First run 6/7 — C1 FAILS (stamped); Phase 7.5
  re-run 7/7 PASS, budgets frozen.** C1 readdir 4.4–9.0× stock (budget 2×) →
  0.986–1.502× after the fast path; C2 sequential 1 MiB read ≈ stock; C3
  checkpoint 25–44 ms at ~11.6k entries under write load (budget 1 s); C4
  rollback 22–40 ms + envelope 20–35 ms (budget 50/1500 ms). Claim side: E1
  fork latency flat at 10× rootfs; E2 ~942 KB forked vs 3.55 MB independent
  (~3.8×); E3 resume 276–312 ms vs cold boot 3198–3442 ms (~11–12×).
  virtiofsd readdir ≈ stock nydusd — transport is not the differentiator.
- **Gate 8 — distribution + cross-host fork. PASSED 2026-07-31, 17/17.**
  Simulated hosts (docker network, loopback proxies): byte counts and hit
  rates topology-faithful; latencies loopback-stamped. B1 cross-peer origin
  bytes 0.41% of the 303 MB blob; B3 cross-host fork memory↔fs consistency,
  roots pairwise distinct post-divergence; B4 remote child packs 21.9–23.7 KB
  each; whole-tree hash oracle identical across arms. Failure matrix all pass:
  origin-down warm (boot from peer cache), origin-down cold (bounded ≤ 60 s),
  dfdaemon-down fallback, scheduler-down warm, torn bundle (clean refusal).
  Recorded consequence: a cold pull fetches the blob from origin exactly once
  however few ranges the guest reads.
- **Gate 4 re-run (Phase 8.5 chunked writes). PASSED 2026-07-31, 11/11.** C1:
  the original absolute VmHWM budget was found miscalibrated — ~512 MiB of
  VmHWM is the guest's own dirty pages via the shared vhost-user memfd
  (transport-inherent on ANY virtio-fs backend); corrected pre-frozen budget
  Anonymous delta ≤ 64 MiB — measured −4 KiB…+1.4 MiB (pre-change staging ≈
  2.1 GiB). C2: 1 MiB novel modification of the committed 512 MiB file grew
  data.pack 1,065,958 B (vs ~512 MiB whole-file rewrite pre-change). C3:
  512 MiB dd+sync 1754–1864 ms — ~0.76× the whole-file path it replaces.
  Conformance suites unmodified (the logical-model-invariance proof).
- **Gate 9a — CAS memory snapshots. PASSED 2026-07-31, 12/12.** M1 split
  550 ms for the 178.7 MB stream; M2 first-capture growth 170.2 MB (94k zero
  records collapse to one chunk), second capture after ≤1 MiB dirtying grows
  10.2 MB (~17× below a second monolithic stream); M3 join 351 ms; 4/4
  children restored (164–197 ms to verified), marker sha256 identical in all
  5 instances.
- **Gate 9.5 — cross-host memory fetch. PASSED 2026-07-31, 12/12.** F2 cold:
  39,009 records / 163.1 MB in 1010 ms, 40 origin requests (4 MiB lazy
  pieces); F2 cross-peer: 2 origin requests, the rest rode peer A's cache;
  F3 warm: 1,241 novel records / 7.27 MB ≤ 16 MiB; F4 stop→last-child-verify
  5320 ms ≤ 7000 (export joined the critical path). Findings: immutable
  artifacts (live-meta.log killed); scheduler IsBadParent straggler exclusion
  root-caused in vendored v2.5.1 and fixed at the origin (nginx/sendfile).
- **Gate 9b — uffd runtime COW. PASSED 2026-08-01, 12/12.** B1
  spawn→injected-ready 510–513 ms; B2 cont→verified 113 ms; B3 light child
  served 9.4 MB of the ~170 MB image (on demand only), heavy child 113.2 MB
  with marker sha256 matching; B4 pc.ram Rss = touched sets, never the full
  512 MiB; B5 the heavy child's 32 MiB dirty left the sibling and the store
  untouched. N children = Σ(touched) against a 1× image.
- **Gate 9.7 — cross-host serve. PASSED 2026-08-01, 13/13.** Cold:
  spawn→ready 337 ms through the fabric; cont→verified 4,599 ms (vs 113 ms
  local — the honest lazy-network cost); 22 origin requests. Warm: 1.0% of
  cold ≤ 2% budget, resume 216 ms. Cross-peer back-to-source — the
  MIN_PIECE_LENGTH finding. Failure arms: peer-proxy kill → bounded retry
  (250 ms/1 s/4 s) then loud serve death and a stalled vCPU; content never
  fabricated.
- **Gate 9c — Firecracker Track A. PASSED 2026-08-02, 44 checks.** Guest root
  on the AgentVFS layer via the new in-tree vhost-user fs device. C1:
  5,486-entry listing matches the host oracle; boot-to-first-command medians
  1282–1294 ms (budget corrected pre-run and stamped: ~1.0 s is the stock
  distro kernel boot — VMM-independent; FC setup is ~20 ms). C3 live control:
  envelope 1022–1036 ms; rollback 9–11 ms. C4 fork with DEVICE_STATE: capture
  381–485 ms, parent survives and keeps working; 4/4 children resume-to-work
  274–333 ms; memory↔fs consistency all 5 instances; bytes 3.6× below
  independent. Failure arms: dead backend → clean HTTP 400, VMM alive;
  non-DEVICE_STATE backend → clean 400; backend kill -9 → guest I/O stalls,
  VMM API-responsive.
- **Gate 9d — FC memory CAS + runtime COW. PASSED 2026-08-02, 43/43.** D1
  512 MiB Full snapshot splits in 832–886 ms; mem.pack growth ~95.9 MB vs
  536.9 MB raw (zero-collapse + dedup). D3 lazy restore 157–176 ms — beats
  9c's eager 274–333 ms; ~16.8 MB served per child. D4 hazard arm
  (load-bearing): the unregistered-mapper hazard is real on both VMMs — FC
  device death / QEMU content corruption — both exact with the VMM-agnostic
  cooperative-registration block. D5 lazy fork parity: N=4, fork 3183–3224 ms
  (split + serve/daemon starts now in-window), per-child resume ≤254 ms; fs
  bytes 3.6×, mem ~94.4 MB one-time vs 4×536.9 MB raw. Failure arms: loud
  activation failure, stall-no-fabrication, corrupt manifests rejected loudly.
  (Later runs: `d4_qemu_unset_hazard_detected` miscalibration loud and flaky
  since 2026-08-08 — FIXED 2026-08-19: the clean-completion leg on 7.0 (the
  guest's uffd-served first touch wins the populate race) is the FINDING the
  arm's own header contract always described — recorded, not forced; same
  treatment for `d4_fc_unset_hazard_detected`'s clean leg (measured the same
  day), 6.17 expectations verbatim, the no-registration/no-backend-stream
  negatives mandatory in every pass branch; r4 pin re-stamped across phases,
  now 444.)
- **Gate 9e — FC cross-host serve. PASSED 2026-08-02, 20/20.** `--firecracker
  --fetch` puts 9.7's fault-driven fetch on the second VMM with no serve-loop
  change. Cold: resume through the fabric 6,905–7,157 ms ≤ 15,000 (warm ~310
  ms), fetching 27.5–28.4 MB of the ~127 MB artifact (~22%) across ~700
  coalesced GETs; consistency + isolation on the remote child. Failure: proxy
  kill → 3 bounded retries then loud death + stalled guest; torn artifact →
  first fetch dies on checksum verification, zero adopted.
- **Gate 10 — speculative-chess on real VM fork. PASSED 2026-08-02, 67/67.**
  One deterministic workload, three mechanisms: regular-det 9.0 s wall;
  spec-det (cgroup) 9.7 s, candidate spinup 16.4 ms; spec-vmfork 40.6 s,
  per-window snapshot ~855 ms (256 MiB) plus ~3×(133 ms fork + daemon
  bring-up). Identical trajectories and hit rates (18/30) across modes — the
  cross-mode oracle held byte-for-byte. The honest win: the winner child's
  reply costs ~0.05 s with the inherited ponder cache (18/18 hits) vs 0.5 s
  cold repay; vmfork cannot overlap speculation with the actor's think (the
  snapshot needs a quiescent guest) — the number Phases 11/12 attack. Kill
  arms: orphans detected, zero leftovers.
- **Gate 11 — memsnap latency. PASSED 2026-08-04, 16/16 ×3 +verify +1
  confirming.** S1 exec:-streamed split: 14–15 ms of work after
  migrate-completed (vs serialized 841–902 ms). S2 parallel hashing:
  byte-identical manifests at 1/2/4/8 threads, speedup 1.11–1.32× (frozen
  low — parse/append-bound in the debug build). S3 mapped-ram: live arm
  GATE11_SKIP on host QEMU 8.2.2; synthetic conformance green. The dormant
  S3 arm's latent capture-boundary bug (captures at the post-GO2 shell — a
  restored child would never print VERIFY_OK) is **guarded mechanically
  2026-08-19**: mapped-ram detected ⇒ GATE11_SKIP mapped_ram_live + the
  synthetic suite, never the broken arm; QEMU_BIN is safe at any value.
  Gate 12 T1 supersedes S3 for the live claim. R1 fault readahead:
  identical results, 7.8–18× fewer fill ioctls, +16–19% overshoot (bound
  150%). R2 thint prefetch: hinted cold cross-host resume 37–59% faster
  (budget 25%), adopted bytes within 8.2%; a hint recorded against another
  manifest exits 1 loud with no QEMU spawned. Margin note: default
  `--readahead 32` raises 9b's light-child served bytes to 27.4 MB of its
  32 MiB budget — passing, narrower.
- **Gate 12 — fork-window latency. PASSED 2026-08-05, 16/16 ×3 +verify
  +regression.** T1 mapped-ram live on vendored QEMU 11.0.91: capture
  1291–1394 ms vs legacy 1283–1406 ms (parity — capture is guest-bound, not
  format-bound); gate9b with QEMU_BIN=11.0.91 passes 12/12 as regression. T2
  P2P-engaging prefetch: second host origin delta **2**, adopted bytes
  identical to the first host's warm, resume 111–216 ms; whole-piece
  amplification reported openly (host A warm egress 71.3–85.2 MB vs 31.1 MB
  adopted). T3 warm pools: QEMU pool assign→ready 271–333 ms vs direct
  407–409 ms (0.68×), N=3 drain concurrent with parent compute; FC pooled
  skeleton puts 4 checkouts in a 335–398 ms window vs the ~1.25 s serial
  anchor. Gate-found fixes: QEMU 11 emits QEMU_VM_COMMAND sections (both
  parsers died — now accepted and validated); serve enables the mapped-ram
  capability on the child QMP before migrate-incoming. Warmup-9 flake
  RESOLVED: two distinct defects with the same stalled-pre-fs signature — (1)
  FC serve skipped the backend's EEXIST event without UFFDIO_WAKE, parking
  nydusd mid-SET_VRING_ADDR (fix: wake on the EEXIST skip; 60/60 post-fix);
  (2) FC fork's SET_VRING_ENABLE is fire-and-forget and a restore's artificial
  kick could be eaten (fix: activate() fences enables with a reply-bearing
  GET_PROTOCOL_FEATURES round trip; 30/30 + 50/50 under jitter).

## Failure Conditions — None Triggered

**Fatal** (central claim fails): no working sandbox fork; non-atomic fork no
quiescence protocol fixes; fork cost scaling with rootfs — **all refuted**
(Gates 6–12: atomic fork on two VMMs, cost flat in rootfs size).

**Serious** (claim narrows): realized once — Gate 7 C1 readdir overhead
4.4–9.0× vs the 2× budget (2026-07-30) — and **closed the same day** by
Phase 7.5 with budgets frozen (re-run 7/7 at 0.986–1.502×). Other recorded
narrowings that shaped the landed design rather than failing it: Gate 5's
visibility envelope (new opens only; re-exec for mapped files), Gate 9d's
unregistered-mapper hazard (cooperative registration now required), Phase 6's
full-private-RAM copies (superseded by 9b/9d runtime COW).

## Non-Goals

- AgentENV integration (convergence possible, not required) — and no
  re-implementation of AgentENV's block-level shape (occupied space;
  file-granularity is the claim).
- Multi-writer distributed filesystem semantics — distribution is git-shaped:
  immutable CAS objects replicate freely (fetch/cache/P2P); mutable branch
  state stays node-local and moves by explicit ref push/pull.
- A custom `virtio-agentvfs` driver — virtio-fs already carries arbitrary FUSE
  opcodes; control verbs ride the daemon API socket (vsock only if an in-guest
  agent is promoted to a requirement).
- Multiple guest branches in one backend process (initially).
- Replacing the C++ FUSE/fuse-t/WinFsp adapters.

## Threat Model

The backend parses guest-controlled FUSE messages on the host — the weakest
link in the microVM isolation story. One backend process per VM; seccomp and
namespace confinement for the backend; fuzz the request parser; Rust on the
parse path; the control channel authenticates and enforces branch isolation.

## What Remains Open

- **Recorded product gaps**: no cross-store merge (Gate 10 spike; merge is M3
  file-apply over vsock); all cross-host latencies loopback-stamped (byte
  counts topology-faithful, no real-network numbers); threat-model hardening
  (seccomp/namespaces, parser fuzzing) declared, not gated — the overlaybd
  survey's attack-surface rider (Kata #12203 page-accounting bypass) adds
  weight.
- **Recorded residual (Phase 39)**: fs-arm in-place rollback guest-state
  resurrection — a kept-open fd's dirty pages (or mmap dirty pages) re-flush
  wholesale from offset 0 over the rewound tree (WRITEBACK_CACHE is
  negotiated on this mount; virtio-fs has no notify channel), so unflushed
  pre-rollback content silently RETURNS for that file — the rollback is
  defeated, not holed. The complementary rewound-log NUL-hole CLASS is
  closed (the Phase 39 shrink window: past-end collapse + stale-view flush
  reconstruction); this class is what the window cannot reach — guest dirty
  pages are fs-arm-invisible (the block
  arm's guest-side apply is the structural answer; p40's fpos witness pins
  the boundary). **Phase 40: the vectors are now NAMED — the rollback
  verb's `delta.open_rewound` lists every file with a WRITABLE handle
  riding the swap (path, daemon fds, `rewound` flag), so the caller can
  restart the workload or pick the block arm; a witness, not a fix.**
  **Phase 42 (2026-08-19): the class is CLOSED spike-side on the block
  arm** — the guest-side drain (spec
  `docs/superpowers/specs/2026-08-19-agentvfs-phase42-block-drain-design.md`):
  stop-first quiesce (two-pass SIGSTOP sweep, all-T wait, dead-man
  watchdog) BEFORE the FIFREEZE — emptying the thaw→apply release window
  by construction — then replacement apply (mkstemp→metadata→rename per
  File op: kept-open fds and MAP_SHARED mmaps are orphaned onto a dead
  inode whose dirty pages flush to nowhere visible). p42 spike
  (`scripts/spike/p42-block-drain.sh` + `p42probe.c` + `rbdrain-apply.c`):
  3/3 `P42_VERDICT[fixed]` PASS — fpos+mmap byte-exactly the rewound
  content across BOTH rollbacks, bash rewound and growing, tickers alive,
  `open_rewound == []` on both verb responses, RBDRAIN `viol=0 ∧
  held=orphaned+closed shared=0`, stop 0–20 ms / apply 2–4 ms, rollback
  windows 225–426 ms inside the 279–407 ms pre-drain band — plus 1/1
  `P42_VERDICT[off]` PASS-DEMO: the pre-drain residual reproduces
  deterministically (fpos NUL-holed at exactly the rewound end,
  `first_nul_off=5`; the mmap ticker's current record resurrected over
  the rewound ring, `firstdiff=10`) — the A/B that makes the closure
  claim honest. Production wiring LANDED 2026-08-19 (Phase 43,
  `benchmarks/agent-state/`): `rbapply --drain` (holder sweep +
  replace-apply + orphan verification + the RBDRAIN line), the driver's
  stop-first sequencing (two-pass sweep, all-T wait, /dev/shm watchdog,
  thaw→apply→CONT, `asrbdrain=0` opt-out), and the adapter's gates A/B
  (`open_rewound==[]` + `viol=0 ∧ held=orphaned+closed`, drain fields
  into verbs-detail.jsonl) — default-ON on the block arm,
  `AGENTVFS_FC_RBDRAIN=0` opts out; zero `src/` diff. 14/14 rbapply_test
  cells; block reset digs ×3 26/26 drain-ON (rollback walls 280–371 ms
  inside the 279–407 ms pre-drain band; drain cost stop 1–3 ms + apply
  6–19 ms at dig scale; `open_rewound_n=0` on every rollback;
  dead_slots=0), fs-arm dig 26/26 unchanged, drain-OFF control 26/26.
  Honest note: `held=0` at the dig's quiescent verb points (gate B binds
  0=0 — the p42 spike is the standing held≥2 class evidence). Phase 44
  LANDED 2026-08-20: gate24 re-baselined drain-ON — PASS 6/6 ×2
  (`gate24-p44-drain-v2` + `-v3` verification); budgets frozen pre-run
  450/600 ms against Phase 43's dedicated-dig walls, the verify run
  FAILED honestly (`C46_DRAIN_FAIL` med=494 max=623), attribution pinned
  the elevation on the tail harvest's sparse `copy_ms` under back-to-back
  cell I/O (205–233 ms in-gate vs 9–52 dedicated; the pre-drain in-gate
  distribution 296–820 ms proves the swing pre-exists — not a drain
  cost), budgets re-frozen 650/900 with the failed run stamped in the
  gate header and baselines-config — never retconned. p42 promoted into
  the standing spike battery alongside p40/p41 (baselines-config §4ac);
  cargo 446/446 + clippy (CI shape) green — `-p agentvfs --all-targets`
  carries 63 PRE-EXISTING test-target lints, CI doesn't gate it, recorded
  not fixed; zero `src/` diff. **The class is CLOSED production-side on
  the block arm** (drain default ON; `AGENTVFS_FC_RBDRAIN=0` /
  `asrbdrain=0` is the continuity-control arm). The fs arm keeps the
  witness with its recorded advice. Formerly recorded here, **resolved 2026-08-19**: (1) gate4
  row5's unlogged-completed-checkpoint race — a check miscalibration, not
  a daemon bug: the spec's row-5 contract is "ref at a consistent previous
  value; store opens", and the daemon's commit-then-ack order (which row
  4's boundary assertion relies on) can legitimately leave the ref one
  commit ahead of the last flushed log line at kill -9. Row 5 now asserts
  the contract: logged-set membership, or the pre-loop value, or a
  completed-but-unlogged checkpoint proven by forward path-set extension
  (`tree_extends`; hashes not compared — a checkpoint can capture a file
  mid-create, size=0 → filled later). Validated 2× 6/6 PASS + four-case
  standalone (forward/backward/same/bogus-root). (2) the p32 spike's
  vanishing ticker — re-diagnosed: NOT death and NOT console/job-control.
  The first ≥0.5 s sleep after the SECOND FC pause/resume over-sleeps
  (4/7 runs fired: ≥8 s, reviving within the following ~3 s, so ~10–11 s
  total; State S in hrtimer_nanosleep, no pending signals, reproduced on
  EITHER vCPU, self-reviving; the other 3 runs clean at slp≈500 ms). The
  old fixed 8 s stop window raced the over-sleep, so the report landed
  after init moved on. An FC pause/resume guest-timekeeping anomaly —
  zero fs involvement in the wedged state, NOT the product (§4ab's
  forensics stand; the dig's production-shape tickers are 18/18). Fixed
  spike-side: the exit report rides the ctl tmpfs fsync'd (now GATED in
  the verdict), the stop window polls for it (30 s), TICKDBG carries
  slp= per-sleep ms, and the alive-but-silent dump stays as true-wedge
  forensics. 3/3 PASS with the final plumbing. The p41 spike
  (`scripts/spike/p41-fc-resume-oversleep.sh` + `p41probe.c`, 2026-08-19)
  then tried to isolate the anomaly below p32's shape: pure-FC arm (no
  devices, no nydusd) 8/8 CLEAN, the vhost-user arm (plain nydusd, no
  agentvfs layer, virtiofs + light FUSE traffic across the pauses) 7/7
  CLEAN, and the served-text arm (v2 + the agentvfs layer — sleepers
  exec'd FROM the served tree with their text pages riding the swaps,
  pauses being p32's real five with the daemon committing/swapping
  through them) 7/7 CLEAN. The v4 arm (VHOSTUSER=3, 2026-08-19) then
  stacked BOTH remaining ingredients on v3's shape — 2 GiB guest RAM +
  p32's full 7-probe storm (mmap-keep×4, cwd-sit, exec-loop, and the
  0.5 s ticker scored as a second sleeper class) crossing pauses 2–5:
  7/7 CLEAN (pilot + 6; only straddle extensions, storm integrity
  verified per run) — the combination refuted and the single ingredients
  refuted a fortiori; 29/29 across the ladder. v4 also exposed a v3
  miscalibration: `p41probe.c` has no `fill` subcommand, so v3's
  MUT2/MUT3 fills were silent no-ops (empty checkpoint deltas); v4 fills
  via `p32probe fill` and verified real swaps (rewound content observed).
  Plain FC pause/resume + CLOCK_REALTIME nanosleep is NOT sufficient,
  nor the device+traffic, nor served-text+swaps, nor +RAM+storm. The
  anomaly stays p32-shaped (4/7 there): its trigger lives in p32's
  residual deltas from p41's shape — the served tree being the guest
  root (full rootfs vs p41's 3-file scratch), the longer wall clock, or
  their exact conjunction — absorbed spike-side by the p32 poll window;
  mechanism open.
- **Recorded flake (2026-08-19)**: one unidentified `cargo test -p agentvfs`
  unit-test failure (fail-fast truncated the aggregate at 238; the failing
  binary's output was not preserved). 12 subsequent `--no-fail-fast` rounds
  green at 444/444 each; chase round 2 same day: 12 further rounds green at
  446/446 each (full logs `out/unit-flake-chase-2026-08-19/`) — 24 consecutive
  green rounds against the one failure; more same-suite rounds are unlikely
  to catch it (better odds: per-binary isolation, or looping the ~60 s
  65-test integration binary under load). Protocol correction: `--no-fail-fast`
  is a cargo flag and must PRECEDE the `--` (`cargo test -p agentvfs
  --no-fail-fast`); the transcribed `-- --no-fail-fast` form is rejected by
  libtest before any test runs, so the earlier rounds cannot have used it
  either. Unreproduced; the chase protocol on recurrence is repeated rounds
  with full logs kept (a mid-edit tree contaminated one round with a compile
  error — never edit `src/` while suite rounds run).
- **Hygiene**: gate11's dormant S3 arm had a latent capture-boundary bug —
  guarded mechanically 2026-08-19 (mapped-ram detected ⇒ SKIP + synthetic,
  never the broken arm; QEMU_BIN safe at any value); Gate 12 T1 supersedes
  it. Fixture gotchas: the FC trajectory is baked into the image (new
  trajectories are new instances); `fc_fixture.sh` re-annotates when
  annotate.py or the frozen trajectory is newer than the baked steps.
  Recorded wart (2026-08-20): gate24's sandbox-cleanup glob
  (`c*/run/cfg.json`) is a no-op — it misses the instance-directory
  level, so cell sandboxes (~23 GB each) accumulate until hand-swept;
  surfaced as an ENOSPC mid-gate24 during Phase 44 (~1.1 TB hand-swept);
  FIXED 2026-08-20: glob `c*/*/run/cfg.json` (the instance-directory
  level) + the rm -rf guard tightened to `dirname(realpath(sandbox)) ==
  root` (only a DIRECT child of the sandbox root can ever be swept —
  never the root itself, never deeper, never outside it) + per-sandbox
  sweep reporting; validated print-only against a real OUT (old glob
  matched 0, new matches 16/16) and on a synthetic tree (root itself,
  outside-the-root, two-levels-deep, invalid-JSON, non-`c*` all
  correctly NOT swept); gate25's cfg.json consumer is a different,
  already-correct guarded shape — gate24 was the only carrier.
- **Deferred / unfunded levers** (each priced; revisit only on product need):
  - Guest page-cache elision from the RAM image — **REFUTED on economics**
    (2026-08-17 census, `scripts/spike/page-cache-census.sh` +
    `src/agentvfs/examples/page_census.rs`): DAX took the durable
    marked share, dedup took the repeats, lazy fetch took the transfer;
    ~135 MiB elidable ⇒ ≤ tens of ms saved once at capture vs ~250 ms per
    restore in serialized uffd refaults — net negative, and it would re-couple
    RAM-restore correctness to fs-checkpoint reachability. Scope: ≤4 GiB cli
    workloads; OSWorld-scale desktop guests unmeasured.
  - fs-path touched-set prefetch — refuted on paper (read serve is 0.5–0.6%
    of the pytest step on both arms; the op floor is first-touch-METADATA-
    bound, which data prefetch cannot touch).
  - uffd fill-thread pool — sized and not funded (serial handler: ~86 µs mean
    fill × ~6.5k faults/restore, largely overlapped with post-restore compute;
    a 2–4-thread pool caps at ≤0.5 s/restore on the ~270 MB re-touch shape;
    the ceiling scales with re-touched working set — revisit if large-memory
    restores become hot).
  - Compiled guest apply helper — measured out (Phase 34: the cost was the
    serial transport window, never the apply; kept, opt-out).
  - `trusted.overlay.redirect` reconstruction into CAS — priced, unfunded
    (Phase 27).
  - vhost-user-channel dirty query — recorded escape (Phase 23), unfunded.
  - Compact merged index (overlaybd production evidence ~16 B/record, <300 KB
    for >50 GB images) — spec input only; feeds roadmap L0.2's open fork
    (CAS-format spill vs separate on-disk structure).

## External Technique Survey — overlaybd (2026-08-15)

containerd/overlaybd's sbimg doc surveyed against the measured record here.
Transport-level wins are NOT portable (Phase 19 priced the block arm
directly); stateless serving and no-copy-up writes are already held at the fs
layer (single-file CAS offset records; Gate 8.5 chunked writes); a merged O(1)
index is refuted as a suspect (§4i); serve-side coroutine concurrency
(PhotonLibOS) is refuted on the FUSE serve path (§4h — serve is 12.7% of wall
post-17). Of three portable candidates, one funded (seekable compression →
Phase 20, landed), one refuted on paper (touched-set prefetch), one spec input
only (compact merged index → roadmap L0.2). Security rider: the doc's
block-interface attack-surface argument adds weight to the recorded
threat-model hardening gap.

## External Technique Survey — FUSE optimization frontier (2026-08-19)

Sources: cberner/fuser, zargony/fuse-rs (legacy — fuser forked from it),
Sherlock-Holo/fuse3 (async; already exposes no_open/no_open_dir, readdirplus,
async direct IO), docs.kernel.org's FUSE doc (queue model, splice,
max_background/congestion backpressure), georgesims21's FUSE explainer.
Structural finding: the userspace libraries differ in serve-loop ergonomics
only — they cannot change which ops the kernel emits or what a round trip
costs; with in-daemon serve at 12.7% of step wall (§4k), library swaps are a
zero-ceiling move. The live work is kernel-side:

- **FUSE_PASSTHROUGH (mainline 6.9)** — per-file backing-fd registration;
  read/write/mmap bypass the daemon entirely.
- **FUSE-over-io_uring (mainline 6.14, Schubert; perf work ongoing)** —
  shared-ring request delivery + COMMIT_AND_FETCH batching; kills the per-op
  read()/write() syscall half on /dev/fuse.
- **Op-count reducers already in the protocol**: negative dentry caching
  (entry_timeout on ENOENT replies — no kernel upgrade needed; a dedicated
  `negative_dentry_timeout` mount option was proposed for FUSE+virtio-fs in
  2023), kernel readdir cache (FOPEN_CACHE_DIR), CACHE_SYMLINKS,
  no_open/no_opendir, ATOMIC_O_TRUNC, parallel dirops, writeback cache.
- **fuse-bpf** — pre-mainline; watch item.

Mapped onto the two transports. Candidates, NONE funded — each needs a census
A/B against the §4f noise band before landing.

Guest path (vhost-user): io_uring/splice/passthrough do not apply — the
transport is already a shared-memory ring and DAX is its bypass mechanism
(Phase 13). Candidate op-elimination levers against the measured op mix
(157k ops/step, lookup 25% / flush 14%, §4i; first-touch-bound, §4l) —
mechanism verification LANDED 2026-08-19 (crate: vendored fuse-backend-rs
0.14.0, `src/vendor/rust-vmm/fuse-backend-rs`; kernel: v6.17 fs/fuse/dir.c,
shared byte-identical by virtio-fs):

1. **Negative dentry caching — LANDED and default-on (owner call
   2026-08-19).** Before this lever, `lookup` returned bare `Err(ENOENT)`
   (vfs.rs:6127) = uncached negative: on the error reply the kernel's
   fuse_lookup calls fuse_invalidate_entry_cache, so every re-lookup of a
   missing name re-issues FUSE_LOOKUP (the 2023 `negative_dentry_timeout`
   mount-option series never merged — the daemon reply shape is the only
   route). The fix is config-grade: reply `Ok(Entry{inode:0,
   entry_timeout})` — the vendored crate passes nodeid 0 + entry_valid
   through untouched at every layer (sync/async dispatch, EntryOut
   conversion, the Vfs router's "Do not hash negative dentry" branch), and
   the kernel caches the negative dentry for entry_valid
   (fuse_change_entry_timeout; revalidate sends nothing while the timeout
   holds). Coherence: inherit the existing 1 s entry_timeout knob — the
   Gate-5 envelope covers a wrongly-cached negative exactly like other
   stale reads. Prerequisite LANDED 2026-08-19: the census had no errno dimension; three
   count-only stage gauges added (`lookup.enoent_miss` /
   `lookup.enoent_probe` / `getattr.enoent_probe`; hooks vfs.rs:6134/6159/
   6166/6216) riding the existing stages channel — `census_join.py
   --stages` prints them, zero format change; getattr-ENOENT ≈ probes only
   (real misses are ESTALE), so the bar keys on lookup. 434/434 + clippy.
   **First census dig LANDED 2026-08-19 (out/p39-enoent-count-1, fsdig8
   linear, plain config, rc/oracle green):** ENOENT is **87.0% of
   exec-phase lookups** (35,311/40,578) — 88.3% on the pytest step
   (34,164/38,704), 92.7% on the loop step, 33.7% in verb windows; probes
   0 everywhere; lookup total within +0.15% of the p16 landmark (run-to-run
   noise). The §4l bound does NOT cover this class: the TTL arms only
   extended POSITIVE caching — bare-ENOENT replies stayed uncacheable at
   every TTL, so negatives were never in the refuted re-access budget. The
   unknown the A/B prices: what share of the ~34k pytest-step misses repeat
   the same (parent,name) within the 1 s window. **A/B LANDED
   2026-08-19 (out/p39-negcache-on-1 vs p39-enoent-count-1, same fsdig8
   linear dig, plain config, n=1 per arm, rc/oracle green):** the knob
   (`AGENTVFS_NEG_ENTRY_CACHE` — reply shape only; the timeout still
   follows the entry_timeout config, so FUSE_TIMEOUT=0 stays uncached)
   cut exec-phase lookups 40,578 → 16,747 (**−58.7%**; pytest step
   38,704 → 15,490, −60.0%) — **68.9% of genuine misses stopped reaching
   the daemon** (35,311 → 10,983). Whole-run lookup 44,802 → 20,417
   (−54.4%). Walls flat inside the §4f band (dig 73.0 → 72.9 s; pytest
   step 18.99 → 19.99 s — no wall claim at n=1; the op-count delta is the
   tight claim, op counts being rep-deterministic). Reading: most ENOENT
   traffic is within-window repeat probing (Python import/namespace/.pyc
   storms); absorption weakest on cold-dcache steps (collect 40.8%) and
   strongest on repeated-path loops (84.6%). Probe sites stay bare-ENOENT
   by design (a cached `.agentvfs-rbpack` negative would hide a
   freshly-served pack mid-rollback); probe gauges 0 on both arms.
   Follow-ups before any default-on: 3-rep dig for the wall read, a
   reset-shape dig (rollback verbs exercise the envelope for cached
   negatives), and the positive-eviction note (positive lookups rose
   +9.4% — dentry LRU pressure from cached negatives, n=1 can't
   establish). **Evidence round LANDED 2026-08-19** (3×3 interleaved
   linear digs out/p39-negcache-{off,on}-{2,3,4} + reset dig
   out/p39-negcache-reset-1, knob ON): the op-count delta REPRODUCES
   tight (exec lookups −60.1%, misses absorbed 69.4%, on-arm miss spread
   0.7% across reps); the positive-lookup rise was n=1 noise (median
   +0.1%). Walls EXCEED the §4f band in the beneficial direction but are
   not decisive at n=3: pytest-step medians 22.65 → 18.74 s (−17.3%),
   dig wall 76.3 → 73.0 s; within-arm trends run opposite and the rep-1
   pair reversed sign (one-sided p≈0.10) — mechanistically plausible
   (~24k fewer round trips × the ~100–200 µs guest-side per-op tax) but 3
   more pairs or a drift check would nail it. Reset dig PASS (26/26, 0 rc,
   45/45 coverage, 12/12 tickers; the rb_pack probe carve-out exercised
   and benign). The recorded gap — the frozen trajectory has zero
   delete/move ops, so the probe-missing → rollback-creates risk was not
   exercised — CLOSED 2026-08-19 by a dedicated spike
   (`scripts/spike/p39-negcache-envelope.sh` + out/p39-envelope-1; fs arm,
   knob ON, IN-PLACE rollback — the exposed mode: restore rewinds the
   guest dcache wholesale, and Phase 38's precise generation bumps cannot
   reach inode-less negative dentries): 3/3 cycles PASS + off-arm control
   — ~229 window probes absorbed down to 4 daemon misses (probe-level
   absorption direct), the file visible with content verified at 601–622
   ms from resume (envelope 1000+250 ms; control arm immediate at 18 ms);
   rollback verb 8–17 ms. **Default FLIPPED 2026-08-19 (owner call):
   default-on, opt-out `AGENTVFS_NEG_ENTRY_CACHE=0`; the p39 spike's
   off-arm was caught silently re-arming (unset = on) and fixed to `=0`;
   the knob is registered in baselines-config.md. Final evidence round:
   7+7 interleaved linear reps — op delta CONFIRMED tight (median −59.3%
   exec lookups, per-rep −58.2…−60.4%; misses absorbed ≈69%); the wall
   claim did NOT meet its pre-registered rank bar — pytest-step medians
   21.56 → 20.15 s (−6.5%) with heavy overlap (one-sided p=0.0265 at
   7+7; 0.24 on the intended 4+4 subset) — recorded as suggestive,
   unproven. WR cell PASS (WR_READBACK hash identical incl. the p20
   reference; WR lookup share 68.1%, delta −36.0% — pre-registered
   smaller than pytest-5631's). No-env reset regression PASS (26/26,
   12/12 tickers — the flipped default is safe in the rollback shape in
   situ). Correction stamped: the rbpack probe sites are exercised only
   by unit tests — the fs-arm guest never looks up the pack name (that
   channel is block-arm); an earlier phrasing claiming probe hits on
   reset-1 was wrong (both reset digs read 0). 437/437 + clippy.
2. **no_open — REFUTED as a restricted shape; full shape is a redesign,
   NOT FUNDED.** The kernel's no_open is per-connection and all-or-nothing
   (error-driven: an ENOSYS to OPEN sets fc->no_open; there is no
   reads-only selectivity) — writable opens skip OPEN too, WRITE arrives
   fh=0, RELEASE is never sent, and a fh=0 write path would need its own
   copy_up — without it, `commit_content_hash` SILENTLY discards the write
   (vfs.rs:4602-4611, the rollback-wins contract); ATOMIC_O_TRUNC must also
   come off (O_TRUNC would be satisfied guest-side only). Wiring gates:
   nydusd's AgentVfs branch sets no_open=false (fusedev.rs — per-handle
   staged writes) and the router merge whitelist passes only DAX bits.
3. **no_opendir-only — feasible, sized, parked.** Eliminates OPENDIR/
   RELEASEDIR pairs + the per-opendir snapshot build (§4i: opendir 4.1k @
   ~260 µs/step, ~2.7% of ops). Shape: readdir/readdirplus gain an fh==0
   branch resolving from _inode, sourcing entries from the 17-O snapshot
   cache graduated to mandatory; the per-handle nodeid pins (they exist
   because of the measured lost-entry-per-page bug, vfs.rs:7810-7825) need
   a pin-at-cache-install / unpin-at-invalidate replacement. Revisit only
   if opendir re-measures hot.
4. Kernel readdir cache (FOPEN_CACHE_DIR) — expected to fall under the §4l
   first-touch refutation; cheap to confirm with the permanent census.
   (CACHE_SYMLINKS is already negotiated — vfs.rs `init`.)

Host product path (/dev/fuse, C++ adapter): `fuse_adapter.cpp` runs the
high-level API with direct_io=1 and all attr/entry/negative timeouts zeroed —
maximal round trips by design (rollback coherence). Levers in headroom order:

1. **io_uring server backend (6.14+)** — kills the per-op syscall half without
   touching semantics.
2. **Passthrough for base-file reads (6.9+)** — constrained by the chunked CAS
   layout (one backing file per FUSE file: whole-file objects or materialized
   blobs only).
3. **Metadata caching where the contract permits** — the zeroed timeouts are
   a coherence choice, not a law; branch-scoped or read-only sessions could
   negotiate nonzero timeouts safely.
4. Writeback cache — measured out (§4j: 3320 ops / 6 ms / 1.4 MB per step —
   nothing to aggregate); stays parked.

Verdict: daemon-side FUSE work is spent; the block arm stays the structural
answer on the guest side, and the kernel work above mostly validates that
choice rather than undercutting it.

## Memory-Snapshot Path — Optimization Backlog (all four landed 2026-08-08)

From the agent-state baselines warmup sweep (5 arms × 3 shapes,
`benchmarks/agent-state/baselines-config.md` §7b): with snapshot sizes
comparable to AgentENV-fc, the fs layer itself was never the cost (fs commit
7–9 ms, fs rollback 21–26 ms). The four levers, in order of measured headroom,
all landed: (1) dirty-range-driven incremental split (Firecracker
`GET /vm/dirty-memory-ranges` — hash only dirtied pages → checkpoint time and
store O(dirty)); (2) memserve-based restore (uffd path serves pages lazily
from the CAS pack → restore O(working set), not O(image)); (3) drop the raw
mem file after split (memory was stored twice per checkpoint); (4) warm-pool
the FC+nydusd pair (landed FC-only: the daemon spawns at claim as the store's
sole RW owner — exactly the rollback's discard semantics; a pre-spawned daemon
on the live store would either recover-truncate the active daemon's unfsynced
appends or break the commit chain past one restore).

## Next Arc — Capture and Block-Arm Improvements (decided 2026-08-21)

Owner direction, six points, in one spec
(`docs/superpowers/specs/2026-08-21-agentvfs-phase56-capture-arc-design.md`;
one capture variable per gate run, the c46-saga house rule):

1. **Pre-fault port closing the p49 stale-inherit hole [landed 2026-08-21, p56]** —
   port `KVM_PRE_FAULT_MEMORY` from the kvcache-ai FC fork (`dcb1186c`,
   clone `/tmp/kvc-fc`) into `thirdparty/firecracker` (virtio-fs-device @
   `a6d4e8f7`, adapt — the target is v1.16.0-dev, not a cherry-pick); wire
   pause → census → pre-fault the pagemap-bit-62-scoped absent set (size
   gate: naive ~4 GiB full-absent pre-fault blows the pause window; pread
   measured 6.7–12× there) → re-walk split via the adapter's curl FC
   channel; the p49 oracle's new prefault arm must flip STALE-PROVEN to
   fresh-reads.
2. **Block-arm async harvest [landed 2026-08-21, p57]** — freeze-point sparse copy
   in-verb (9–52 ms), parse/apply/commit land post-verb while the guest
   runs (~155–295 ms/verb off the 1114 ms-class wall; the RAM half
   dominates, no fs-arm parity promised); CAPTURED→LANDED durability
   watermark replaces triple-durable-at-return; rollback walls land
   synchronously by design.
3. **Gate isolation + block-arm live re-baseline [landed 2026-08-21, p58 — flip NOT taken: the live-ON gate FAILED c46 on max (3854 vs 1100) under a certified window; the p53 opt-in STANDS on regression-class evidence, mechanism open]** — `sudo systemd-run --scope` (AllowedCPUs/
   IOWeight/IO caps on nvme0n1p1/MemoryHigh+Max, then `sudo -u zzh`
   inside; no user manager, password sudo); protocol freeze 900/1100 →
   isolated control gate (must converge toward the 216–283 ms dedicated
   tails, else STOP) → isolated p47 block A/B (≥2× must reproduce) →
   isolated gate24 block-live-ON ×2 → flip criteria (all-pass, new stamp
   with tripwire arithmetic, net-wall accounting, consumer sweep incl.
   gate25/p27, owner approval). Under clean isolation a c46 breach becomes
   regression evidence — the environment excuse expires.
   **p59 follow-up (landed 2026-08-21, mechanism CLOSED, mitigation opt-in):**
   the "~7× posture sensitivity" reading is refuted — under a held 2–4 GiB
   writeback backlog BOTH postures inflate into the same 1.1–2.9 s tail class
   (p59c: live rb-c1 346/2070/2879, stock 334/1980/1657; the separating law
   over 18 legs: async image-builder overlap ≥1.2 s or residual storm
   io.some ≥50 ⇒ inflated 7/7, exposure ≤0.5 s ⇒ flat 11/11). Posture shifts
   EXPOSURE PROBABILITY only (live's 1.9–2.2 s checkpoint cadence lands rb-c1
   mid-build 5/5; stock's long checkpoint + in-pause dump sync_all usually
   pushes past the storm) — the p58 stock control's 551 was a phase-luck
   draw. The storm source is the per-commit async image builder (2.6–3.2 GiB
   staging + mke2fs per commit, duty 29–32% of gate wall; rollbacks kick
   builds too). Mitigation: `AGENTVFS_FC_CAPTURE_DIR` relocates the harvest
   copy + parse scratch off-device (p59d knob-ON: parse 108–172 / copy
   16–77 ms on every leg vs p59c's 484–1991 / 290–1355 inflated); the
   on-device land copy-back residual (0.6–1.9 s under storm) is the open
   p60 candidate (async copy-back = state-triple durability contract change
   = spec territory; builder-side storm reduction trades fork-readiness =
   owner call). Full record: baselines-config §4al; gate24 STAMPED #5.
   **p59-v2 (2026-08-22, the armed v2 cell — FAILED twice, flip stays
   vetoed):** gate24 live-ON + capture_dir armed FAILED c46 on both budgets
   in both runs (walls [3180,1758,874] med 1758; [3102,1527,2765] med 2765).
   The knob worked as built (copy 17–32 / parse 103–172 ms flat on all 6
   legs) — every inflated tail is now the on-device land copy-back residual
   (85–94%), under an in-gate storm harsher than the p59d injection (Dirty
   peaks 5.7–6.2 GiB, builder walls 12.5–21.9 s). The exposure law held
   6/6. Blocking item = the p60 spec (§4am; gate24 STAMPED #6).
   **p61 resolution (2026-08-22 — the flip's gate leg is GREEN):** p60a/p60b
   measured out (pacing stretched the storm +46%; debounce's sizing premise
   was false — the real ck→rb gap is 3.8–6.3 s); the winning lever is
   `AGENTVFS_FC_LAZY_BUILD` (opt-in) — the speculative per-commit builder
   kick suppressed, killing the storm at the source with zero contract
   change. Armed gate v3 (live + capture_dir + lazy) PASSED c46 in both
   runs ([652,435,455] med 455; [629,505,534] med 534), rollbacks flat
   inside the v1/v2 inflation regime (Dirty 1.2–1.5 GiB, io.some 13–21),
   net wall 1010/1048 s = fastest live-ON ever recorded. Priced trade: one
   synchronous ensure_image build per dig prepare (6.8–15.6 s) + a fork to
   an unbuilt root pays a full sync build; c5 walls unmoved. p60c (async
   copy-back) shelved unless eager fork-readiness must coexist with live.
   Consumer sweep GREEN 2026-08-22 (§4aq): gate25 armed PASS (cold sync
   mint 6158 ms intact under lazy; manifests 626==626) + p27 armed PASS
   (RDPROBE_OK; regression cell green; zero `built` lines in either log).
   The only remaining flip leg is owner approval (§4an–§4aq; gate24
   STAMPED #7).
   **p62 flip LANDED (2026-08-23, owner-approved option A):** live +
   lazy_build + capture_dir=/dev/shm/agentvfs-capture are the block-arm
   DEFAULTS (adapter-side; daemon serde defaults untouched), with the
   p62 capacity guard (capture fs unusable or < 2× upper ⇒ loud
   on-device fallback, never a mount failure). Zero-env certification ×2
   PASS (c46 med 453/387, max 468/492, net 914/939 s — the fastest
   configuration ever through gate24). The p53/p58 veto is CLOSED on
   evidence (§4ar; gate24 STAMPED #8, tripwire frozen pre-run: med >900
   or max >1100 breach, any wall >800 early warning).
   **p63 (2026-08-23 — the flip's last loose end CLOSED, the hazard
   falsified):** the residual-drain dig (10 digs on the flipped default)
   measured a foreign Dirty mass-expire ≤4.5 GiB across the verb ⇒ FLAT
   (three clean overlaps, 277–347 ms, inside the HOLD band); the p61
   1008 ms excursion re-attributes to the stamped bursty host-stall
   class (caught unaided in drain-4: 691 ms, land-residual-owned,
   io.some 0.6, no drain). The exposure law keeps its two arms; the
   third candidate is a NON-arm. The 1 Hz sampler folded into the
   gate24 driver (GATE24_SAMPLER=0 opts out), dogfooded zero-env: PASS,
   c46 med 424 (§4as).
4. **PARKED, design input only**: AgentENV-style shared read-only base
   image + per-child CoW overlay for fork fanout — their ublk refcounted
   template sharing is the one axis their design beats ours; our store
   economics (1–16 MB/fork) already beat their 0–581 MB dedup-thermal.
5. **FUSE reducers** (io_uring backend / passthrough base reads /
   branch-scoped metadata caching) **stay unfunded** — re-evaluate only if
   the fs arm remains default after p57.
6. **Comparison-record note**: AgentENV ≥ v0.1.3 is stale-safe by default
   via KVM dirty tracking — every recorded agentenv-fc number (§3b, the
   7.41 s frame) describes pin 07933a6 + mincore; a future re-baseline
   measures a different baseline on both axes (correctness fixed, tracking
   tax added).

Audit provenance: kvcache-ai/firecracker fork verified at `dcb1186c`
(clone `/tmp/kvc-fc`; endpoint follows the tracking knob, vm.rs:329-340);
aenv-deps release = `90288c39`, predating the pre-fault API.

## Expected Progression

```text
spike (boot / staleness envelope)                 [done]
-> vendor nydus                                   [done]
-> core port + format v2                          [done]
-> single-file storage engine                     [done]
-> impl FileSystem: one nydusd                    [done]
-> boot + mutate + durability contract            [done]
-> control plane + live rollback                  [done]
-> SANDBOX FORK (memory + filesystem, Track A)    [done — the deliverable]
-> performance gate (C1 realized, closed by 7.5)  [done — re-run 7/7]
-> chunked writes (8.5)                           [done — Gate 4 re-run 11/11]
-> dragonfly + cross-host fork (8)                [done — Gate 8 17/17]
-> mem CAS (9a) · cross-host fetch (9.5)          [done — 12/12 each]
-> uffd runtime COW (9b) · cross-host serve (9.7) [done — 12/12, 13/13]
-> FC device (9c) · FC mem CAS+COW (9d) · x-host (9e) [done — 44, 43, 20]
-> speculative-chess VM fork (10)                 [done — 67/67]
-> memsnap latency (11) · fork-window (12)        [done — 16/16 ×3 each]
-> virtio-fs DAX window (13)                      [done — gate13 14/14; latency refuted cold, store elision stands]
-> rename-stable identity (14)                    [done — gates 2/4/9d green; salt-on-collision follow-up]
-> multi-queue serving (15)                       [done — gate15 8/8; perf refuted, default 1]
-> residual attribution dig (16)                  [done — gate16 17/17; op-count mechanism confirmed]
-> targeted reducers (17)                         [done — gate17 22/22; serve lever exhausted at 12.7% of wall]
-> guest cache TTL cell (18)                      [done — refuted; op floor is first-touch-bound]
-> block-hybrid comparison arm (19)               [done — S2 SHIPS 7.01 vs 17.33 s; parked, then funded → 24]
-> CAS seekable compression (20)                  [done — store −61%/−74%; wire −25.6%/−50.1%; SHIP gated-off]
-> writable DAX (21)                              [done — gate21 16/16]
-> exact DAX-window dirty tracking (22)           [done — gate22 10/10; KVM bitmap, logging free]
-> ranged CAS ingestion, v4 identity (23)         [done — gate23 22/22; 10 vs 111 ms A/B SHIP]
-> block-hybrid spec + spikes (24)                [done — S-a/S-b/S-c ALL PASS]
-> block-hybrid implementation (25)               [done — agentvfs.block, harvest, builder, adapter]
-> comparison gate (26)                           [done — gate24 6/6; 7.07 vs 17.30 s; WR ~10×]
-> REDIRECT_DIR + cross-host child (27)           [done — vmlinuz-dax; gate25 PASS, cold mint 6.7 s]
-> redirect reconstruction + inverse harvest (28) [done — warm x-host fork ~1 s; pure-CAS vmstate]
-> tail-extract + wired restore + inplace (29)    [done — jbd2/e2fsck fix; 164 ms inplace]
-> xattr-lossless manifest + inplace priced (30)  [done — fs arm Gate-5 class; block restore stays default]
-> block-arm image GC (31)                        [done — images derived; CAS truth]
-> RAM-free checkpoints (32)                      [done — CKPT=fs 24–35 ms fs-arm]
-> batched-fetch rollback pack (33)               [done — RB_PACK_INO root cause; apply is syscall-bound]
-> freeze-point verbs (34)                        [done — jbd2 checkpoint corruption fixed; helper refuted]
-> manifest-over-pack v2 (35)                     [done — apply 1159–1259 → 50–51 ms]
-> incremental harvest + sparse copy (36)         [done — inplace AT/UNDER the restore floor]
-> in-place default flip + gate24 re-baseline (37)[done — block default inplace; 6/6 post-freeze]
-> fs-arm in-place swap continuity (38)           [done — precise invalidation + orphan sweep; 18/18 tickers]
-> stale-write shrink window; gate9d d4 legs (39) [done — p40 3/3 + 2 demos; 444/444; digs 26/26 ×4; 2× 43/43]
-> open-fd witness (40)                           [done — verb names the vectors; p40 PASS; 446/446 + clippy]
-> optional: kata                                 [cleared 2026-08-19 — QEMU and Firecracker included directly]
-> block-drain spike (42)                         [done — stop-first quiesce + replacement apply closes the Phase 39 class spike-side on the block arm; p42 3/3 fixed PASS + 1/1 off PASS-DEMO; production wiring is Phases 43-44]
-> block-drain production wiring (43)             [done — rbapply --drain + driver stop-first sequencing + adapter gates A/B, default-ON block arm; 14/14 cells; block digs 26/26 x3 drain-ON (280-371 ms, in-band) + fs 26/26 + off control; zero src diff]
-> block-drain gate: gate24 re-baseline (44)      [done — PASS 6/6 x2 drain-ON; budgets 650/900 re-frozen with the miscalibration stamped (verify-run FAIL kept, never retconned); p42 in the battery; 446/446 + clippy; zero src diff]
-> memsnap release flip (45)                      [done 2026-08-20 — the split tooling debug->release: every prior split/dump_us baseline was a debug build; 3-6x on the split itself; §4ad]
-> no-file live split spike (46)                  [done 2026-08-20 — the adapter (FC's ancestor) brokers the paused FC's guest_mem memfd (pidfd_open+pidfd_getfd+pass_fds; a sibling memsnap gets EPERM under yama=1); memsnap split --live mincore-walks the same present set, byte-identical manifest vs the file split on one paused instant, 845 vs 7331 ms]
-> live split wired + state-only FC (47)          [done 2026-08-20 — AGENTVFS_FC_LIVE (legs 2-4): parity until vendored-FC a6d4e8f7 (state-only snapshot/create, gitlink-pinned) killed the in-pause throwaway Diff write; the checkpoint RAM half ~8-10 s -> a 0.4-1.8 s in-pause window, verb e2e 1.19-1.72x; block-arm A/B 2.23-2.59x]
-> swap-pressure spike (48)                       [done 2026-08-20 — guest_mem swap-out census under host anon pressure + staleness oracle + brokered-mlock evidence (6 MiB held 1536/1536 pages under 27 GiB, ~16 ms/GiB populate; needs RLIMIT_MEMLOCK raised); its pread confound absorbed by p49's method fix]
-> stale-inherit oracle + the c46 saga (49-53)    [done 2026-08-20/21 — p49 STALE-PROVEN on BOTH arms (a swapped re-dirtied page inherits parent bytes; FC's own mincore-Diff has the same hole — live adds no new risk class; ~27 GiB operating bound recorded); live default ON both arms then FAILED c46 three verification runs (p50 max 1059 vs 900; p51 max 4144 vs 2500; p53 MED 1788 vs 650); five mechanisms instrumented + falsified (p51/p52 spikes; FADV/REWARM recorded opt-in); p53 resolution: live SCOPED to the fs arm, block arm stock, budgets back to 650/900; gate24 STAMPED #2]
-> scoped-verify FAIL + dedicated dig (54)        [done 2026-08-20 — the p53-resolution verification run FAILED c46 on the median anyway (713 vs 650); the same-hour dedicated dig measured tails 216-283 ms / ckpts 1.5-3.3 s vs in-gate 634-749 ms / ~13 s median — environment, not regression; budgets re-frozen 900/1100 (never numerically bumped since); gate24 STAMPED #3]
-> pre-arc baseline (55)                          [done 2026-08-21 — the both-knobs-OFF shared-environment c46 re-measure (489 ms) closing the saga (p55 PASS) — the posture the p56/p57 legs started from]
-> pre-fault stale-safe live capture (56)           [done 2026-08-21 — oracle ARM4 FRESH vs live/stock STALE; A/B 6/6 + cost 6/6; p56b/p56c swap-evidence gates landed same day: guest-scoped proven-safe skips 9/9, prefault_us 8.4-9.7 ms]
-> block-arm async harvest (57)                     [done 2026-08-21 — knob AGENTVFS_FC_ASYNC_HARVEST default OFF; shed 170-190 ms in-band; three failed rounds stamped + fixed (commit_internal / pre-pause pairing preflight / failure-path never-strand); 475/0 + TREES_MATCH x5]
-> isolated gate + block-arm live re-baseline (58)  [done 2026-08-21 — isolation tooling + noise preflight shipped; control PASS 6/6 (c46 med 451, convergence directional); live A/B 3.55-3.95x; live-ON gate FAIL c46 max 3854 vs 1100 — environment excuse expired, the p53 opt-in STANDS on regression-class evidence; gate24 STAMPED #4; mechanism open]
-> tail-storm mechanism + capture_dir knob (59)      [done 2026-08-21 — posture fragility REFUTED (p59c injected backlog: both postures inflate 1.1-2.9 s; law = builder-overlap >=1.2 s or io.some >=50; posture = exposure probability only); AGENTVFS_FC_CAPTURE_DIR landed opt-in (p59d: parse 108-172 / copy 16-77 ms under saturation; land copy-back residual open = p60 candidate); 479/0; gate24 STAMPED #5]
-> knob-ON live-ON gate v2 (59-v2)                  [done 2026-08-22 — FAILED c46 on both budgets in both runs ([3180,1758,874] / [3102,1527,2765]): copy/parse cured on all 6 legs, the on-device land copy-back residual (85-94% of inflated tails) breaches under the in-gate storm; exposure law held 6/6; the live flip stays vetoed, p60 spec blocking; gate24 STAMPED #6]
-> builder pacing + debounce (60a/60b)              [done 2026-08-22 — both landed opt-in and MEASURED OUT: pacing cut Dirty -33% but stretched builds +46% (law held 4/4 under pacing); debounce coalesced storms -31% but the real ck->rb gap is 3.8-6.3 s, not ~2 s; 485/0; the de-phasing direction closed]
-> lazy_build + armed gate v3 (61)                  [done 2026-08-22 — the speculative builder kick suppressed (opt-in): harness 3/3 inside budgets under injection, then the armed gate (live+capture_dir+lazy) PASSED c46 x2 ([652,435,455] med 455 / [629,505,534] med 534; net wall 1010/1048 s = fastest live-ON ever); the flip's gate leg green on evidence; consumer sweep + owner approval remain; 488/0; gate24 STAMPED #7]
-> consumer sweep + armed-bundle flip (61s/62)      [done 2026-08-22/23 — gate25+p27 armed PASS (zero built lines, the sync mint intact; §4aq); then owner-approved option A: live + lazy_build + capture_dir=/dev/shm/agentvfs-capture DEFAULT ON adapter-side + the p62 capacity guard (capture fs unusable or < 2x upper => loud on-device fallback, never a mount failure); zero-env certification PASS x2 (c46 med 453/387, max 468/492, net 914/939 s = the fastest configuration ever through gate24); the p53/p58 veto CLOSED on evidence; 491/0; §4ar; gate24 STAMPED #8 — tripwire frozen pre-run: med >900/max >1100 breach, any wall >800 early warning]
-> residual-drain dig + sampler fold-in (63)        [done 2026-08-23 — the flip's last loose end CLOSED: the residual-drain hazard FALSIFIED on the flipped default (a foreign Dirty mass-expire <=4.5 GiB across the verb => FLAT — 3 clean overlaps, 277-347 ms, inside the HOLD band; the drain trigger took 4 development misses, stated plainly); the p61 1008 ms excursion RE-ATTRIBUTED to the stamped bursty host-stall class (caught unaided in drain-4: 691 ms, land-residual-owned, io.some 0.6, no drain); the exposure law keeps TWO arms (the third candidate is a NON-arm); the 1 Hz sampler folded into gate24 (GATE24_SAMPLER=0 opts out) — zero-env dogfood PASS 6/6, c46 med 424 max 499, 930 samples over 934.6 s; §4as; the p61 consolidated-report pointer corrected (evidence = p61-{on,off}-* dirs)]
```

## References

Verified in-tree (pinned trees as of each phase): QEMU
`hw/virtio/vhost-user-fs.c`, `hw/virtio/vhost-user.c` (`thirdparty/qemu`);
nydus `src/bin/nydusd/virtiofs.rs`, `rafs/src/fs.rs`,
`rafs/src/metadata/mod.rs`, `service/src/fs_service.rs`,
`service/src/block_device.rs`, `service/src/block_uffd.rs`,
`service/src/fs_cache.rs` (`thirdparty/nydus`, reference only — build input is
`src/vendor/nydus/`); pinned crates from `thirdparty/nydus/Cargo.lock` (`vhost
0.15.0`, `vhost-user-backend 0.21.0`); Kata `virtcontainers/nydusd.go`,
`qemu.go`; AgentENV `src/sandbox/backend.rs`,
`src/sandbox/firecracker/sandbox.rs`; Firecracker
`src/vmm/src/devices/virtio/vhost_user.rs`; AgentVFS C++
`src/cas/platform/linux/fuse_adapter.cpp`, `src/cas/working_tree.h`,
`src/cas/object_store.h`; roadmap `docs/roadmap.md`; per-phase specs
`docs/superpowers/specs/`; design document
`docs/design/agent-state-as-a-file.md`.

External: [virtio-fs
specification](https://github.com/oasis-tcs/virtio-spec/blob/master/device-types/fs/description.tex),
[Linux virtio-fs
documentation](https://www.kernel.org/doc/html/latest/filesystems/virtiofs.html),
[fuse-backend-rs](https://github.com/cloud-hypervisor/fuse-backend-rs).
