# AgentVFS as a Writable Branchable Layer over RAFS

- Status: research sequence complete through Phase 23 (condensed revision, 2026-08-16)
- Branch baseline: `explore` at `8e4f783`
- Original: revision 4 (2026-08-01), superseding revisions 1–3; full text in git history
- This file keeps decisions, results, and open items. Evidence chains and per-phase
  detail live in `docs/superpowers/specs/` (one spec per phase) and the gate
  scripts in `scripts/`.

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
  Firecracker); SaveVM rides QMP migrate. Decision: QEMU directly; Kata remains
  a later deployment target.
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

## Research Sequence — Status

All phases complete. One spec per phase in `docs/superpowers/specs/`.

- **Phase 0 — spike** (2026-07-28): three unknowns answered (stack boots; host
  mutation visible ~2 s with attr/data tear; device state reachable with no
  dependency patch). Binding consequences: Phase 3's inode table owns the
  generation counter as runtime state; Phase 2's format work includes link
  identity in the one migration.
- **Phase 1 — vendor Nydus** (2026-07-29): workspace builds; `rafs_smoke.rs`
  proves `RafsSuper` + `BlobDevice` as a library (incl. the
  `alloc_bio_vecs(..., user_io=true)` read recipe).
- **Phase 2 — core port + format v2** (2026-07-29): ~4.5k LOC; hardlink group
  ids with write-through-group semantics, xattr storage, special-file kinds,
  uid/gid; C++ reads v2; conformance oracles, property tests, fuzz targets,
  rootfs round-trip.
- **Phase 2.5 — single-file CAS** (2026-07-29): pack engine (records, recovery,
  refs, compaction); 7-case crash matrix; dual-backend root-hash equality.
- **Phase 3 — FileSystem impl, one daemon** (2026-07-29): `vfs.rs` /
  `inode_table.rs`; nodeids never reused; explicit 1 s timeout defaults;
  vendored nydusd + `FsBackendType::AgentVfs` (marked blocks).
- **Phase 4 — boot, mutate, durability contract** (2026-07-29): three tiers —
  Visible (flush/release), Durable bytes (guest fsync → pack fsync), Committed
  (checkpoint = serialize + write_ref; SIGTERM/SIGUSR1 triggers) — with
  WRITEBACK_CACHE off. Gate-caught fixes: sparse-delta ancestor synthesis;
  bounded nydusd SIGTERM exit.
- **Phase 5 — control plane + live rollback** (2026-07-30): five apisock verbs
  (checkpoint/rollback/branch create/select/status); ControlState mutex;
  `swap_tree` rebuild with bump-all-live-generations for atomic invalidation.
- **Phase 6 — sandbox fork, Track A** (2026-07-30): save/restore_state (inode
  table *verbatim*, generations included — the resumed kernel trusts its
  caches); **layered pack store** (`parent_store` read-only, merged-index
  dedup, child-local refs) — the fork topology; DEVICE_STATE + dirty-logging
  handshake in nydusd. Capture = QMP `stop` → `migrate file:` — one stream
  carries RAM + the AgentVfs blob, so the memory↔fs pairing is structural.
  Honest accounting: children get full private RAM copies (no stock-QEMU COW
  exists); the dedup claim was the filesystem half (RAM-side sharing is 9b).
- **Phase 7 — performance** (2026-07-30): claim side decisive; C1 readdir
  narrowing realized (4.4–9.0×) and **closed the same day** by Phase 7.5
  (prefix-range writable-tree iteration, single-pass `walk_children_inodes`
  replacing the O(n²) `get_child_by_index` loop, by-nodeid readdirplus refs).
- **Phase 8 — Dragonfly + cross-host fork** (2026-07-31): configuration and
  orchestration; the parent's pack is copied inside the capture stop window
  (append-only, quiescent) and transferred as the explicit ref push; children
  open it as `parent_store`. Key finding: dfdaemon v1.4.5 Range requests bypass
  P2P unless `proxy.prefetch: true` — nydusd is a Range-only client, so that
  flag is what makes the base distribute P2P at all.
- **Phase 8.5 — chunked writes** (2026-07-31): blobs > 1 MiB stored as deduped
  1 MiB chunk records plus a manifest keyed by the whole-file hash; streaming
  write path with constant-bounded memory; the logical object model stays
  whole-file (conformance oracle untouched).
- **Phase 9a — CAS-shaped memory snapshots** (2026-07-31): `memsnap split`
  parses the migration stream into deduplicated 4 KiB chunks in `mem.pack` plus
  a per-snapshot manifest (ramblock layout + page→chunk hashes + verbatim
  device tail + paired FS root); `memsnap join` regenerates a valid stream.
  Same-day follow-ups: `compact()` preserves the memory half; manifest v2
  (bitmap + non-zero hashes).
- **Phase 9.5 — cross-host memory fetch** (2026-07-31): immutable per-snapshot
  export artifact (`snap-<manifest-hex>` = mman ‖ mtail ‖ distinct non-zero
  chunk records); the target range-fetches only the records its mem.pack lacks,
  each frame + checksum + re-hash verified; restore stays the local 9a path.
  Live-`meta.log` design died at the gate (dfdaemon completed tasks are
  immutable) — hence immutable artifacts.
- **Phase 9b — uffd-served memory restore (runtime COW)** (2026-08-01):
  children boot from a page-light stream (`join --light`) with `-incoming
  defer`; a per-child `memsnap serve` (the child QEMU's parent — Yama) injects
  a uffd MISSING registration via ptrace (CRIU compel-style), then serves every
  guest fault from the CAS image. The QEMU-postcopy alternative died on the
  vhost PAGEFAULT veto and the rust-vmm mem-table echo gap (recorded in the
  spec). Clean-page sharing is architecturally impossible with vhost-user +
  stock QEMU (share=on; KSM doesn't scan memfd; shmem uffd is VMA-scoped) —
  realized instead as "1× in the store + Σ(per-child touched) resident".
- **Phase 9.7 — cross-host serve** (2026-08-01): 9b × 9.5 — fault-driven fetch:
  pre-warm manifest + tail, then each local miss fetches the coalesced missing
  run (window 32 = 129 KiB), verifies, adopts, serves. Bounded retry then loud
  serve death; content is never fabricated. Measured finding: dfdaemon skips
  the scheduler for ≤ 4 MiB ranges (MIN_PIECE_LENGTH), so fault-granular
  batches go back-to-source.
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
  QEMU 8.2.2); thint touched-set prefetch; fault readahead. Deferred: guest
  page-cache elision (changes what "RAM image" means; reconstructible from the
  paired fs checkpoint — explicitly out of scope for Phase 12), warm pools and
  scheduler-engaging fetch (both landed in Phase 12).
- **Phase 12 — fork-window latency** (2026-08-05): **T1** mapped-ram live on
  the vendored QEMU 11.0.91 (`QEMU_BIN` override; the full 9a/9b flow re-run on
  it as regression). **T2** big-run prefetch: artifact-order missing runs
  floored/padded to > 4 MiB spans ride the scheduler (the 9.7 MIN_PIECE_LENGTH
  finding closed); on-fault window stays 32 records. **T3** warm pools:
  one-shot slots (drain and respawn — uffd registrations are per-mm; FC can't
  re-load); QEMU slot = spawned + injected + dupped, parked; FC slot = serve
  (manifest deferred) + nydusd + FC pre-configured, uffd registrations stay
  restore-driven. Follow-up: `ChunkSource` is `&self` with internal
  synchronization — plan under the state lock → network GET unlocked →
  adopt+commit under the lock, with a condvar in-flight registry (the Gate-12
  head-of-line is gone).

## Decision Gates — Results

Every gate: budgets frozen before the run, never retconned; 3 consecutive runs
+ 1 independent verification unless noted; miscalibrations stamped as-is.
Scripts in `scripts/`.

- **Gate 0 — spike. PASSED 2026-07-28.** Guest boots on stock nydusd over
  vhost-user-fs-pci; host-side mutation guest-visible in ~2 s.
- **Gate 1 — conformance. PASSED 2026-07-29.** Rust and C++ cores agree on root
  hashes across the `cas-digest` oracles; the pack backend conforms through the
  same oracle (tree hashes are storage-layout-independent).
- **Gate 2 — read path. PASSED 2026-07-29, 11/11.** RAFS base through the
  layer: 3,457-entry listing, hardlinks (links=2), symlinks, FIFO/unix types,
  loader exec, sha256 equality with host originals, `user.*` xattr, mutation
  smoke.
- **Gate 3 — boot. PASSED 2026-07-29, 18/18.** Guest root *is* the layer
  (switch_root); all 10 pseudo-fs mounts land; boot-to-first-command
  1689–1799 ms over 3 runs.
- **Gate 4 — mutation + durability. PASSED 2026-07-29.** 7 rungs + checkpoint
  (metadata burst, executable replacement, 1,027-entry archive, build mix,
  sqlite 10k rows integrity ok, 512 MiB large file, sparse-beyond-1 GiB EFBIG
  by design, random writes sha256-verified) + 6-row durability matrix matching
  the three-tier contract (kill -9 under load → last checkpoint; fsync ≠
  checkpoint demonstrated via orphan list; SIGTERM → checkpoint; SIGUSR1
  boundary exact). Stamped: 512 MiB staged write VmHWM 2.66 GB → fixed in
  Phase 8.5.
- **Gate 5 — live rollback. PASSED 2026-07-30, 12 checks.** API checkpoint ==
  SIGUSR1 root; zero MIXED observations past the envelope; staleness envelope
  ~1.01–1.03 s at 1.0 s timeouts (bound 3.0 s); rollback op 9–11 ms; final
  state atomic; restart at the rolled-back ref; branch verbs guest-visible;
  400/401-style error paths; apisock owner-only. Recorded narrowings: within
  the cache window an open()+read can observe new content behind old size
  (converges at expiry, never past the envelope); a fd pinned across rollback
  fails clean EIO; mapped pages stay stale — claim stands as **rollback visible
  to new opens within the envelope; re-exec/remap required for running binaries
  and mapped files.** Zero-timeout cost: the find+head workload runs ~2.2×.
- **Gate 6 — sandbox fork. PASSED 2026-07-30 (Track A), 8 checks.** N=4:
  capture 927–945 ms; fork latency (stop → last child verified) 1713–1748 ms;
  per-child resume-to-first-useful-work 304–371 ms vs ~1.7 s cold boot (~5×);
  memory↔filesystem consistency in all 5 instances (held-fd read == fresh-open
  read == in-RAM expected bytes); branch isolation; child-failure isolation;
  physical bytes 3.7× below N independent sandboxes (child packs ≈ 1/38 of the
  parent store). Snapshot = full 512 MiB RAM copy (recorded stock-QEMU
  limitation).
- **Gate 7 — performance. First run 6/7 — C1 FAILS (stamped); Phase 7.5 re-run
  7/7 PASS, budgets frozen.** C1 readdir 4.4–9.0× stock (budget 2×) →
  0.986–1.502× after the fast path; lookup 0.914–1.785×; stat 0.693–0.850×;
  open 1.385–1.897×. C2 sequential 1 MiB read ≈ stock (page-cache speed). C3
  checkpoint 25–44 ms at ~11.6k entries under write load (budget 1 s). C4
  rollback 22–40 ms + envelope 20–35 ms (budget 50/1500 ms). Claim side: E1
  fork latency flat at 10× rootfs (child pack flat 85.8–88.3 KB); E2 ~942 KB
  forked vs 3.55 MB independent (~3.8×); E3 resume 276–312 ms vs cold boot
  3198–3442 ms (~11–12×). Root causes fixed: O(n²) `get_child_by_index` dirent
  rescans; per-child name re-resolution in readdirplus (guest serves getdents
  via READDIRPLUS exclusively). virtiofsd readdir ≈ stock nydusd (transport is
  not the differentiator); native ext4 reported as the floor. Arm-A daemon
  VmHWM 2.9–3.0 GiB reproduced → Phase 8.5.
- **Gate 8 — distribution + cross-host fork. PASSED 2026-07-31, 17/17.**
  Simulated hosts (docker network, loopback proxies): byte counts and hit rates
  topology-faithful; latencies loopback-stamped. B1 cross-peer origin bytes
  0.41% of the 303 MB blob (P2P served 302 MB to the second peer); B2 warm
  same-host origin bytes 0; B3 cross-host fork memory↔fs consistency, roots
  pairwise distinct post-divergence; B4 remote child packs 21.9–23.7 KB each;
  whole-tree hash oracle identical across localfs/cold-P2P/warm-peer/cross-peer
  arms. B5 boots 1236–1755 ms across D0–D3; B6 cross-host fork 1670–1702 ms;
  B7 resume 242–319 ms. Failure matrix all pass: origin-down warm (boot from
  peer cache), origin-down cold (bounded ≤ 60 s, daemon responsive),
  dfdaemon-down fallback, scheduler-down warm, torn bundle (clean refusal, no
  silent wrong tree). One vendored change (`backend-registry` re-enabled,
  marked block). Whole-task consequence recorded: a cold pull fetches the blob
  from origin exactly once however few ranges the guest reads.
- **Gate 4 re-run (Phase 8.5 chunked writes). PASSED 2026-07-31, 11/11.** C1:
  the original absolute VmHWM budget failed on first run and was found
  miscalibrated — smaps showed ~512 MiB of VmHWM is the guest's own dirty pages
  via the shared vhost-user memfd (transport-inherent on ANY virtio-fs
  backend); corrected pre-frozen budget Anonymous delta ≤ 64 MiB — measured
  −4 KiB…+1.4 MiB (pre-change staging ≈ 2.1 GiB). C2: 1 MiB novel modification
  of the committed 512 MiB file grew data.pack 1,065,958 B (vs ~512 MiB
  whole-file rewrite pre-change). C3: 512 MiB dd+sync 1754–1864 ms — ~0.76× the
  whole-file path it replaces. Conformance suites unmodified (the
  logical-model-invariance proof). Gate-caught, fixed pre-counted-runs: a C2
  false-pass (measurement initramfs missing /tmp); a premature-spill
  dedup-economy bug (growth 3,163,170 → 1,065,958 B).
- **Gate 9a — CAS memory snapshots. PASSED 2026-07-31, 12/12.** M1 split
  550 ms for the 178.7 MB stream; M2 first-capture growth 170.2 MB (under the
  stream size — 94k zero records collapse to one chunk), second capture after
  ≤1 MiB dirtying grows 10.2 MB (corrected ≤16 MiB budget — ~5.1 MB/snapshot
  fixed manifest+tail metadata recorded openly; ~17× below a second monolithic
  stream); M3 join 351 ms; 4/4 children restored from the regenerated stream
  (164–197 ms to verified), marker sha256 identical in all 5 instances.
  Wire-format facts pinned by unit tests: the config section carries no
  header/footer; the CONTINUE block context persists across ram sections.
  Same-day follow-ups: compact() preserves the memory half; manifest v2 →
  per-snapshot manifest 4.33 MB → ~1.3 MB (growth2 7.2 MB).
- **Gate 9.5 — cross-host memory fetch. PASSED 2026-07-31, 12/12.** F2 cold:
  39,009 records / 163.1 MB in 1010 ms, 40 origin requests (4 MiB lazy pieces);
  F2 cross-peer: 2 origin requests (first single-piece range served
  back-to-source — recorded), the rest rode peer A's cache, 1133 ms; F3 warm:
  1,241 novel records / 7.27 MB ≤ 16 MiB after ≤1 MiB dirtying (vs a second
  172 MB stream); F4 stop→last-child-verify 5320 ms ≤ 7000 (export joined the
  critical path). Gate findings: immutable artifacts (live-meta.log killed);
  scheduler IsBadParent straggler exclusion root-caused in vendored v2.5.1 and
  fixed at the origin (nginx/sendfile — variance collapsed).
- **Gate 9b — uffd runtime COW. PASSED 2026-08-01, 12/12.** B1
  spawn→injected-ready 510–513 ms; B2 cont→verified 113 ms (heavy and light);
  B3 light child served 9.4 MB of the ~170 MB image (on demand only), heavy
  child 113.2 MB through the fault path with marker sha256 matching; B4 light
  child pc.ram Rss 9.6 MB vs heavy 113.3 MB — touched sets, never the full
  512 MiB; B5 the heavy child's 32 MiB dirty left the sibling and the store
  untouched. N children = Σ(touched) against a 1× image.
- **Gate 9.7 — cross-host serve. PASSED 2026-08-01, 13/13.** Cold:
  spawn→ready 337 ms through the fabric; cont→verified 4,599 ms (vs 113 ms
  local — the honest lazy-network cost); 7,090 records / 29.3 MB adopted
  against 9.4 MB served of the ~176 MB image; 22 origin requests. Warm: 1.0%
  of cold ≤ 2% budget, resume 216 ms. Cross-peer: 22/22 back-to-source — the
  MIN_PIECE_LENGTH finding. Failure arms: peer-proxy kill → bounded retry
  (250 ms/1 s/4 s) then loud serve death and a stalled vCPU; serve kill -9 →
  stall; content never fabricated.
- **Gate 9c — Firecracker Track A. PASSED 2026-08-02, 44 checks.** Guest root
  on the AgentVFS layer via the new in-tree vhost-user fs device. C1 boot/read:
  5,486-entry listing matches the host oracle, all type/xattr/write checks;
  boot-to-first-command medians 1282–1294 ms (budget corrected pre-run and
  stamped: ~1.0 s is the stock distro kernel boot — VMM-independent; FC setup
  is ~20 ms). C2 mutation/durability ported. C3 live control (Gate 5 shape):
  envelope 1022–1036 ms; rollback 9–11 ms. C4 fork with DEVICE_STATE: capture
  381–485 ms, parent survives and keeps working; 4/4 children resume-to-work
  274–333 ms (one full 512 MiB MAP_SHARED mem-file copy each); memory↔fs
  consistency all 5 instances; branch isolation; fork 1438–1585 ms; bytes 3.6×
  below independent. Failure arms: dead backend → clean HTTP 400, VMM alive;
  non-DEVICE_STATE backend → clean 400; backend kill -9 → guest I/O stalls, VMM
  API-responsive.
- **Gate 9d — FC memory CAS + runtime COW. PASSED 2026-08-02, 43/43.** D1
  512 MiB Full snapshot splits in 832–886 ms; mem.pack growth ~95.9 MB vs
  536.9 MB raw (zero-collapse + dedup). D2 eager join-restore passes 9c's C1
  set. D3 lazy restore 157–176 ms — beats 9c's eager 274–333 ms (no 512 MiB
  copy per child); ~16.8 MB served per child. D4 hazard arm (load-bearing): the
  unregistered-mapper hazard is real on both VMMs — FC device death
  (zero-instantiated avail-ring page destroys used_event) / QEMU content
  corruption (pre-snapshot buffer reads zeros) — both exact with the
  VMM-agnostic cooperative-registration block. D5 lazy fork parity: N=4,
  consistency + isolation, fork 3183–3224 ms (the ~840 ms split and ~1.25 s of
  serve+daemon starts now in-window), per-child resume ≤254 ms; fs bytes 3.6×,
  mem ~94.4 MB one-time vs 4×536.9 MB raw. Failure arms: loud activation
  failure, stall-no-fabrication, corrupt manifests rejected loudly.
- **Gate 9e — FC cross-host serve. PASSED 2026-08-02, 20/20.** `--firecracker
  --fetch` puts 9.7's fault-driven fetch on the second VMM with no serve-loop
  change. Cold: resume through the fabric 6,905–7,157 ms ≤ 15,000 (warm ~310
  ms), fetching 27.5–28.4 MB of the ~127 MB artifact (~22%) across ~700
  coalesced GETs; consistency + isolation on the remote child. Warm ≤ 2%.
  Cross-peer back-to-source (MIN_PIECE_LENGTH holds on the FC form). Failure:
  proxy kill → 3 bounded retries then loud death + stalled guest; torn artifact
  → first fetch dies on checksum verification, zero adopted.
- **Gate 10 — speculative-chess on real VM fork. PASSED 2026-08-02, 67/67.**
  One deterministic workload, three mechanisms: regular-det 9.0 s wall;
  spec-det (cgroup) 9.7 s, candidate spinup 16.4 ms; spec-vmfork 40.6 s,
  per-window snapshot ~855 ms (256 MiB) plus ~3×(133 ms fork + daemon
  bring-up). Identical trajectories and hit rates (18/30) across modes — the
  cross-mode oracle held byte-for-byte. The honest win: the winner child's
  reply costs ~0.05 s with the inherited ponder cache (18/18 hits) vs 0.5 s
  cold repay; vmfork cannot overlap speculation with the actor's think (the
  snapshot needs a quiescent guest) — the number Phases 11/12 attack. Merge is
  M3 file-apply over vsock (spike: no cross-store merge exists; dual-frontend
  daemon provably unsupported). Kill arms: orphans detected, zero leftovers.
- **Gate 11 — memsnap latency. PASSED 2026-08-04, 16/16 ×3 +verify +1
  confirming.** S1 exec:-streamed split: 14–15 ms of work after
  migrate-completed (vs serialized 841–902 ms); stop→split-done 1337–1444 ms;
  the streamed store passes the 9a check set. S2 parallel hashing:
  byte-identical manifests at 1/2/4/8 threads, speedup 1.11–1.32× (frozen low —
  split is parse/append-bound in the debug build). S3 mapped-ram: live arm
  GATE11_SKIP on host QEMU 8.2.2 (capability ≥ 9.0); synthetic conformance
  green. **Do not run gate11 with a mapped-ram-capable QEMU_BIN — the dormant
  S3 arm has a latent capture-boundary bug; Gate 12 T1 supersedes it** (warning
  stamped in the gate11 header). R1 fault readahead: identical guest-visible
  results, 7.8–18× fewer fill ioctls, +16–19% readahead overshoot (bound 150%).
  R2 thint prefetch: hinted cold cross-host resume 37–59% faster (budget 25%),
  adopted bytes within 8.2%; a hint recorded against another manifest exits 1
  loud with no QEMU spawned. Gate-found fixes: thint transport (export-thint +
  --hints-file); SERVED exit line printed zeros (latent since 9b) → exact live
  stats per fault. Margin note: default `--readahead 32` raises 9b's
  light-child served bytes to 27.4 MB of its 32 MiB budget — passing, narrower.
- **Gate 12 — fork-window latency. PASSED 2026-08-05, 16/16 ×3 +verify
  +regression.** T1 mapped-ram live on vendored QEMU 11.0.91: capture
  1291–1394 ms vs legacy 1283–1406 ms (parity — capture is guest-bound, not
  format-bound), split(t8) 637–732 ms, eager mapped child 279–300 ms, lazy
  mapped child spawn→ready 306–407 ms; legacy smoke arm on the same binary is
  the regression; gate9b with QEMU_BIN=11.0.91 passes 12/12. T2 P2P-engaging
  prefetch: second host origin delta **2** (pre-warm residue only), adopted
  bytes identical to the first host's warm, resume 111–216 ms; whole-piece
  amplification reported openly (host A warm egress 71.3–85.2 MB vs 31.1 MB
  adopted). T3 warm pools: QEMU pool assign→ready 271–333 ms vs direct
  407–409 ms (0.68×), N=3 drain concurrent with parent compute; FC pooled
  skeleton puts 4 checkouts in a 335–398 ms window vs the ~1.25 s serial
  anchor. Gate-found fixes: QEMU 11 emits QEMU_VM_COMMAND sections (both
  parsers died on them — now accepted and validated); serve now enables the
  mapped-ram capability on the child QMP before migrate-incoming (sniffs the
  stream config). Warmup-9 flake RESOLVED (spike post-mortem): two distinct
  defects with the same stalled-pre-fs signature — (1) FC serve filled a
  guest/backend-shared page for the guest first, then skipped the backend's
  EEXIST event without UFFDIO_WAKE, parking nydusd mid-SET_VRING_ADDR (fix:
  wake on the EEXIST skip; 60/60 post-fix); (2) FC fork's SET_VRING_ENABLE is
  fire-and-forget and a restore's artificial kick could be eaten (fix:
  activate() fences enables with a reply-bearing GET_PROTOCOL_FEATURES round
  trip; 30/30 baseline + 50/50 under jitter). Follow-up landed: split-mutex
  removed — `ChunkSource` `&self` with internal sync and a condvar in-flight
  registry; `cargo test -p agentvfs` 291/291, clippy clean.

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

- **Rename-stable overlay identity — LANDED Phase 14 (2026-08-14).**
  The recorded multi-queue blocker is closed. Overlay identity is a minted
  inode id (AVAT tag 4, `derive_inode_id(content, creation_path)` —
  deterministic, rename-invariant) instead of the path; NodeKey =
  `Base(ino) | Overlay(id) | OverlayShared(id)` (the shared variant mirrors
  the `agentvfs.shared` block marker so sever/nlink discriminate groups
  without a tree scan). Rename does ZERO identity-table work — V-A keeps a
  locked paths-only `rewrite_prefix` for dispatch freshness (sub-ms at
  table sizes; V-B dentry chains deferred until it measures hot). The race
  fix proper: publishers run WT-publish + identity-table transitions in one
  identity-lock section; resolvers probe unlocked and revalidate under the
  lock, so no interleaving mints a duplicate nodeid. `link()` propagates
  the source id (group join O(members)→O(1); `derive_link_group_id`
  deleted). Format: AVT2 tree bodies untouched; AVAT tag 3 decode-aliases
  legacy group ids; mount-time migration mints wholesale (`format` marker;
  rollback to a pre-migration root unsupported); fork StateBlob v1→v2.
  Spec: docs/superpowers/specs/2026-08-14-agentvfs-phase14-rename-stable-identity-design.md.
  Evidence: cargo 325/325 (incl. copy-up/rename-vs-lookup storm tests —
  one nodeid per id — and a v3 migration test; the proptest pinned the
  virtual-transparency rename regression), clippy clean, gate2 11/11,
  gate4 11/11 + 6/6, gate9d 42/43 (sole miss = the documented 7.0-kernel
  d4_qemu_unset_hazard_detected miscalibration, loud since 2026-08-08 and
  flaky across runs; r4 pin re-stamped to 325), gate14 sphinx linear
  spot cell green. Two bugs the suite caught: a dir_snapshot revalidation
  counting tombstones its probe never sees (deterministic re-probe
  livelock), and recheck_node's blind spot for base nodes under
  synthesized virtual dirs (rename of such a dir → ENOENT).
- **Kata as a deployment target** (QEMU or Cloud Hypervisor only) — the one
  named progression item not done; orchestration work, not research.
- **DAX — LANDED v1 (2026-08-14, gate13 14/14 ×2, A/B recorded).** The
  re-rank (2026-08-13, below) held: the per-op FUSE/vhost-user round-trip
  path was the §4b residual, and FlacIO's factor analysis said the
  in-place page cache is the bigger half of the win. What shipped: a
  shared-memory DAX window on the FC fork's virtio-fs device (memfd +
  own KVM memslot, outside the RAM image), generic vhost-user
  SHMEM_MAP/UNMAP on the backend-req channel, per-inode DAX
  (`-o dax=inode` + FUSE_ATTR_DAX on base regular files), daemon-side
  chunk→blob-offset map pipeline with content oracle, and a
  mapping-registry re-map at restore (REPLY_ACK-fenced before resume).
  Spec: docs/superpowers/specs/2026-08-13-agentvfs-phase13-dax-design.md.
  Three findings the sketch did not foresee: (1) upstream fuse_dax
  deadlocks when an inode is evicted inside the virtio-fs completion
  worker (synchronous REMOVEMAPPING waits for a reply only that worker
  can deliver — captured live; unfixed upstream) → we ship
  `kernel-dax/` (6.17.13 + async-removemapping patch, virtiofs built
  in) and DAX runs default to it; (2) a copy-up flipping a marked file
  under a guest-cached S_DAX inode ENOSYSes all later reads → `copy_up`
  declines mutations of marked files (the v1 write hole, fail-fast
  EACCES), and `dax_prefixes`/`dax_exclude_prefixes` scope the mark to
  read-hot trees (`/opt/miniconda3`, `/usr`, minus `conda-meta`) so
  agent edits in /testbed keep the plain copy-up path; (3) restore
  needed the GPA re-allocation skip + the backend-req thread
  spawn-before-send fix (circular wait). A/B (fsdig7 3+3 interleaved,
  baselines-config §4g): 3310/3310/3296 SHMEM_MAPs per on-cell, 0
  mutation declines, steps neutral on the warm dig (both arms ride
  memory-speed caches — the off-arm's page cache arrives warm inside
  the snapshot), interpreter-startup step ~11% (0.236→0.209 s median),
  baseline store ~13.7% smaller (168.7→145.6 MB median — guest page
  cache for marked files never enters the RAM image). The cold-boot
  follow-up (2026-08-14, §4g, out/p13-dax-cold-ab: fsdig8, guest
  drop_caches before each fs-heavy step, 3+3 interleaved) **refuted the
  latency premise for a local backend**: the off arm's cold steps match
  its own warm medians (run 20.66 cold vs 21.05 warm) — per-op FUSE
  round trips to a warm host blobcache cost ~nothing at this
  working-set scale, so DAX's matrix-delivered value is the store
  elision (reproduced: 138.7 vs 160.7 MB) plus interpreter-start gains
  (0.20 vs 0.25 s, tight), NOT step latency; the record matrix stays
  non-DAX. Scoped by v1's mark set: /testbed traffic rode FUSE on both
  arms, so what is refuted is the marked bulk-byte trees' data-path
  tax — the §4b fs+mm residual is not marked-tree data round trips;
  suspects narrow to /testbed small-file + metadata round trips
  (multi-queue serving) and the mm side.
  Writable DAX (copy-up + dirty tracking at checkpoint) — LANDED Phase
  21 (2026-08-16; spec
  docs/superpowers/specs/2026-08-16-agentvfs-phase21-writable-dax-design.md;
  gate21 16/16, gate13 14/14 with the B4/B5 arms inverted to the
  writable contract, cargo 377/377, house clippy clean). The design as
  shipped: the mark never lapses (a DAX-marked file keeps FUSE_ATTR_DAX
  across copy-up — the guest cannot un-mark a live inode); copy-up
  materializes a per-inode scratch file (<store>/dax-scratch/, fsync'd,
  wiped at mount) that all later mappings of the node target (READ→RO,
  WRITE→RW); WRITE setupmapping accepted iff scratch-backed, else the
  loud EACCES stays. Dirty tracking is conservative whole-file (dirty =
  any live WRITE grant; §4 of the spec records the KVM-dirty-bitmap and
  ranged levers as unfunded follow-ups); commit ingests dirty scratches
  through the existing chunk funnel (dedup absorbs the unchanged share),
  creating the overlay entry when a rollback left the node base-only.
  save_state force-ingests + commits when anything is dirty, so fork
  captures window content exactly. Rollback re-materializes scratches in
  place under the swap_tree barrier (window pages are MAP_SHARED — no
  daemon-initiated unmap exists upstream), shrink-under-live-mapping
  zero-fills the tail and defers the truncate to the last REMOVEMAPPING.
  Restore re-materializes + re-maps RW per writable StateBlob record
  (blob v3; v2 decodes all-RO; per-record failures warn and continue,
  summary line unconditional). Two bugs the gate caught and the fix
  round closed: scratch (re)materialization had no base fallback (a
  node rolled back to a root where its path is base-only was zeroed /
  restore EIO'd — shared ScratchSource helper now resolves CAS-or-base),
  and attr_for/attr_reply_flags ESTALE'd on that node state (base
  fallback added — the mark can't lapse). Recorded semantics: a live-fd
  fstat can lag the rolled-back size by the guest attr timeout
  (fresh-open stat is exact — open-fd attr caching, not a daemon
  error); a no-write rollback with a live WRITE mapping creates a
  base-content-identical overlay entry at the next commit (the dirty
  bit can't distinguish potential from actual writes — semantically
  invisible). Gate evidence: W2 mmap write + msync oracle, W3
  checkpoint 23 ms commit wall with CAS hash flip + fresh-daemon plain
  readback, W4 rollback under live mappings (content + shrink),
  W5 snapshot→kill→restore with 2 writable re-maps + post-restore write
  persisted. Costs: commit +23–31 ms with 1 MiB dirty; free when no
  marked file is written (registry scan only). r4 pin 366 → 377. The re-rank
  followed the §4b residual attribution (baselines-config.md: the
  surviving ~3.3× on fs+mm-mixed steps is the per-op FUSE/vhost-user
  round-trip path) plus the FlacIO factor analysis (FAST'25 liu-yubo:
  trace-accurate prefetch alone buys 8.6–22.8%; adding the in-place
  page cache buys 24.2–50% — the I/O-stack shortcut is the bigger half,
  matching §4e's ~7% blobcache-prefetch ceiling). Does NOT fix metadata
  round-trips: that path's reducers are multi-queue serving (Phase 15 —
  landed, then refuted as a latency reducer by measurement, §4h) and
  the Phase 7.5 readdirplus batching (landed).
  Exact window dirty tracking (KVM bitmap) — LANDED Phase 22
  (2026-08-16; gate22 10/10; no spec, design notes here). Closes two
  Phase 21 weaknesses: the re-dirty gap (a window write through a
  STILL-LIVE mapping after a commit re-set nothing — such content could
  miss the next checkpoint until an unrelated FUSE op re-dirtied) and
  grant-only whole-file ingest. Two findings shaped the design:
  soft-dirty/pagemap never see KVM guest writes (EPT-side dirty bits —
  the CRIU-style host trick is dead for a device memslot), so the KVM
  dirty bitmap on the window memslot is the only correct source; and
  ranged CAS INGESTION alone saves nothing (dedup already makes clean
  chunks free — the real cost is the whole-file blob-hash pass, and
  composing that hash from chunk subtree CVs is blocked by the
  "blob"||le64(len) prefix shifting BLAKE3 chunk boundaries; the
  recorded escape if a gate ever shows the hash pass hot: blake3 1.8.5
  hazmat exposes merge_subtrees_{non_root,root} + left_subtree_len, or
  a v4 chunk-list entry identity — a conformance call for the owner).
  What shipped: the FC fork registers the window slot with
  KVM_MEM_LOG_DIRTY_PAGES and exposes GET /vm/dax-window-dirty
  (fetch-and-clear KVM_GET_DIRTY_LOG; hex of little-endian u64 words;
  boot and restore both covered via create_dax_window); the daemon
  takes "fc_api_sock" in the mount config, fetches once per commit, and
  attributes pages→nodes through the live writable-mapping registry.
  Per-scratch decision: ingest on attributed pages || fuse_dirty (new
  ScratchRec flag — truncate/utimens only; rollback re-materialization
  is clean by construction) || deferred truncate || (potential dirty ∧
  ¬airtight); skip otherwise. Airtight = a live writable mapping on the
  node AND zero unattributed pages window-wide (a mapping removed after
  a write leaves its pages unattributable — the write-then-close shape
  stays whole-file by design). Fetch failure = Phase 21 conservative
  mode; a mid-pass ingest error re-arms every live-write scratch (the
  fetch cleared the bitmap — evidence re-created, not lost). The
  checkpoint verb response gains ingested / dax_skipped_clean /
  dax_tracked / dax_dirty_pages. Gate evidence: T2 attributed ingest
  (1 page, 27 ms wall), T2B idle-commit skip with a live mapping
  (12 ms), T3 the gap case ingested with no new grant, T4 the B|C
  content oracle through a fresh daemon plain mount; gate21 16/16 +
  gate13 14/14 on the dirty-logging FC (the untracked fallback intact);
  cargo 380/380, house clippy clean, fork api_server 80/80 + parse
  test. Perf A/B (throwaway 4×64 MiB fresh-page bursts with a commit
  between rounds, release FC): 185/208/201/203 ms pre-patch vs
  168/203/203/198 patched — window-slot dirty logging costs nothing
  measurable on this host. r4 pin 377 → 380. Deferred: ranged ingestion
  proper (the hash-composition/v4 decision above) — the bitmap already
  tells WHICH chunks changed, so funding it is a hash-identity call,
  not a tracking call.
  Ranged CAS ingestion (v4 chunk-list identity) — LANDED Phase 23
  (2026-08-16; spec
  docs/superpowers/specs/2026-08-16-agentvfs-phase23-ranged-ingest-design.md;
  gate23 22/22; cargo 405/405, house clippy clean). The owner call on
  the Phase 22 deferral: the tree names chunked content by the
  MANIFEST-BODY hash (`object_hash(b"bman", le64(total_len) ‖ count u32
  ‖ count×32B)` — the existing body layout, hashed under its own tag)
  instead of the whole-file stream hash. The hazmat escape is refuted
  on paper, no spike needed: the 12-byte "blob"‖le64 prefix leaves
  every 1 MiB CAS-chunk boundary at input offset ≡ 12 (mod 1024), so
  no chunk-level stored value is a blake3 subtree CV of the prefixed
  stream — composition is impossible without re-reading the content at
  any API level; and the stored chunk hashes are over "chunk"-tagged
  bodies besides. Store versions "4\n"/"5\n" (v4 / v4+zstd):
  AGENTVFS_STORE_V4 at creation, mode from the version file at open,
  old binaries fail closed, dir layout gets no v4 mode. All four
  chunked write sites derive identity by mode; the Phase 8.5 staged
  commit's pass-2 re-read of pack-resident chunks is SKIPPED on v4
  (the chunk list is the key — a second, non-DAX win). The splice:
  tracked ∧ v4 ∧ airtight ∧ ¬fuse_dirty ∧ no deferred truncate ∧
  chunked predecessor ⇒ re-read+re-hash only chunks intersecting the
  bitmap-dirty spans, reuse the rest from the predecessor manifest (no
  read, no probe — the same-store reachability invariant); copy_up's
  own chunked path mints the predecessor at the fault, so even the
  first commit splices (gate23 t3). IngestStats + the checkpoint verb
  gain dax_ranged_reused/rehashed. Two bugs gate23's first run caught
  and the fix round closed: (1) the splice's one-live-writable-mapping
  precondition was unreachable on real guests — a large MAP_SHARED
  region faults in 2 MiB granules (five write mappings on one file
  measured); attribute now returns file-offset spans directly (each
  dirty page → its unique covering mapping → that mapping's foffset
  shift) and the precondition is gone; (2) save_state's dirty fetch
  deadlocked against snapshot/create — a synchronous HTTP callback
  into the FC that is itself synchronously waiting for this state
  blob (two serialized 5 s read-timeout stalls measured) — and the
  flag-only conservative fallback then MISSED bitmap-only dirt: the
  window lives outside the RAM image, so a fork resumed from such a
  snapshot would silently serve pre-write bytes. save_state now never
  fetches and re-arms every live-write scratch for the conservative
  whole-file pass (the Phase 21 snapshot guarantee preserved; a
  vhost-user-channel dirty query is the recorded unfunded escape).
  A/B (gate23 ab cell; 256 MiB marked file, 4 KiB bursts, 3+3
  order-alternated, over-idle walls): v3 whole-file 104–111 ms vs
  v4-ranged 9–10 ms — SHIP (pre-registered bar ≤ 5% + 5 ms; the v3
  arm tracked-but-declining pins the version-driven fallback).
  Content oracles byte-exact through a fresh daemon (the
  {0,4,8,12,20}-spliced big.bin + {0,1}-spliced plain.bin); rollback
  under a live mapping and the post-restore splice (255/1) green.
  Conformance: v3/v4 roots of the same fixture differ by design with
  byte-level read equivalence; mixed-version artifact adopt v3↔v4
  pinned verbatim; cas_digest prints a store-mode line on stderr
  (oracle stdout untouched); the C++ corpus has no >1 MiB case
  (recorded gap — conformance.rs comment). Re-run contract: gate21
  16/16 + gate13 14/14 on the v3 default (DAX contract intact, incl.
  the save_state change on the no-sock path), gate9e 16/16 on the
  fabric (REGRESS=0; warm_serve_adoption 1.8% under the re-budgeted 5%
  bar), gate2/gate4 spots on v4 green. gate4 row5 failed once on the
  first v4 run, then passed on the v4 repeat AND the v3 control — the
  unlogged-completed-checkpoint race (store head one ref-write ahead
  of the last flushed log line at kill -9), version-independent,
  recorded as a flake. r4 pin 380 → 405.
- **Multi-queue serving (metadata round-trips) — LANDED Phase 15
  (2026-08-14); perf premise REFUTED, default stays 1.** Knobs: nydusd
  `--request-queues N` + FC `num_request_queues` (9c's surface, first
  exercised) → N request queues, N daemon worker threads (hiprio on
  worker 0). The daemon serve path was rebuilt to make concurrency real:
  direct `VhostUserBackend` impl (the crate's RwLock-Mut shim
  write-locks `handle_event` — a hidden second serializer beyond the
  backend mutex), the Phase 6 drain re-based on a quiesce flag +
  vring-guard rendezvous (no per-kick shared state; the guard
  acquisition IS the in-flight wait), per-queue OnceLock vring stash,
  per-worker exit eventfds. Correctness all green (gate15): N=4
  functional dig, rename-exchange storm with single-ino oracles (Phase
  14's race class end-to-end), SIGTERM clean join, QEMU migrate-mid-dig
  at N=4 with post-restore oracle. **But the latency claim failed
  measurement twice** (baselines-config §4h): synthetic parallel
  metadata dig is 1.25× SLOWER at N=4 (245→305 cs; the single worker
  batches kicks and is never saturated), and the real fsdig8 dig is
  neutral at N=2 (wall 74.2 = 74.2, pytest step 18.99 vs 19.39 inside
  §4f noise, checkpoints identical). The §4b per-op suspect narrows from
  queue serialization to per-op path LENGTH: reducers that cut op count
  (readdirplus, landed) or remove round trips wholesale (block-hybrid,
  parked), plus the mm side. The knob stays for saturated-worker shapes
  (many-vCPU guests, bulk non-DAX copy).
- **Residual attribution dig — LANDED Phase 16 (2026-08-14); mm suspect
  refuted in-window, op-count mechanism confirmed, split measured.**
  Permanent off-by-default census (`AGENTVFS_CENSUS_DIR`): per-opcode
  count+serve-time timers on all 32 AgentVfs FileSystem methods, uffd
  fault/fill counters in memserve_fc, 250 ms JSONL sampler, and an
  in-band step-marker channel (setxattr on the mount root, intercepted
  before the tree — the §4d guest-clock-lag lesson rules out timestamp
  joins). gate16 17/17 (op-count oracles, marker isolation, synthetic
  overhead A/B 12 cs = 12 cs). Dig A (fsdig8 3+3, `out/p16-census-ab`,
  join `census_join.py`): the pytest step costs **157k FUSE ops**
  (tight across reps; lookup 25% / flush 14% / getattr 12%), Σ daemon
  serve ≈ 46% (median) of the ~13.5 s gap vs the §4b null-parity
  frame, with fsync + opendir ≈ 60% of serve time; **ZERO uffd faults
  on every exec step, all reps** — the mm suspect is dead for the
  exec-step budget. The §4b residual is thereby measured end-to-end
  as op count × per-op cost: ~half inside the daemon (targeted
  reducers: fsync batching / Phase 4's deferred WRITEBACK_CACHE,
  opendir path), ~half in vhost-user transport + guest-kernel per-op
  overhead — the share only wholesale removal (block-hybrid's in-guest
  cache) cuts. Spec:
  docs/superpowers/specs/2026-08-14-agentvfs-phase16-residual-attribution-design.md.
- **Block-hybrid (parked; the shape if §4b's "block-backing variant" ever
  unparks).** Block-backing = expose a virtual block device (virtio-blk/ublk)
  served host-side from the store; the guest mounts ext4/EROFS and does its
  own page cache + readahead — agentenv's null-parity trick (§4b: 7.41 vs
  8.05 s). CAS survives unchanged: pack store, blake3 dedup, and O(1)
  branch/fork/rollback head records are storage layout, not interface; only
  the index changes (block-extent→chunk vs path→blob). In-tree precedent:
  vendored nydus `block_device.rs`/`block_uffd.rs` (Phase 0); overlaybd LSMT
  proves COW-over-CAS blobs. Full block-backing stays parked: the guest owns
  fs metadata, so file-granular rollback/branch — the load-bearing claim vs
  AgentENV — would require parsing guest ext4 out of the COW stream (the
  "complexity" in §4b). Hybrid shape: the immutable base ships as a block
  device (EROFS image stored as CAS chunks — bulk reads get guest-native
  caching), the writable delta stays virtio-fs agentvfs (mutations are
  low-traffic), guest overlayfs unions them; the runtime-boundary quiesce
  protocol extends to two backends. Ordering vs DAX: DAX first (keeps the
  claim, fixes data+mm, shrinks capture); block-hybrid only if DAX's numbers
  don't close the 3.3×. 2026-08-14 cold-A/B coda: DAX shrank capture
  (13.7%, twice-reproduced) but did not close the latency residual —
  and in doing so proved the residual is NOT data-plane round trips
  (cold ≈ warm through local vhost-user). That undercuts block-hybrid's
  data-plane mechanism (the in-guest block page cache), but redirects
  its justification: an in-guest ext4/EROFS also removes METADATA
  round trips, now a prime residual suspect alongside /testbed
  small-file traffic. Still parked — multi-queue serving attacked the
  same metadata path without giving up file-granular rollback and was
  MEASURED (Phase 15, §4h): neutral-to-slower on both dig shapes, so the
  in-guest-page-cache removal of metadata round trips is now the ONLY
  untried structural reducer of that suspect. 2026-08-14 Phase 16 coda
  (§4i): the suspect is now MEASURED — 157k ops/pytest step (lookup 25%
  / flush 14% / getattr 12%), residual = op count × per-op cost, ~half
  in-daemon (fsync + opendir ≈ 60% of serve time — targeted-reducible
  without giving up anything) and ~half transport + guest-kernel per-op
  (only block-hybrid's in-guest cache removes it). The decision point
  is no longer "does the metadata path matter" but "targeted reducers
  first (cheap, claim-preserving) vs block-hybrid for the transport
  half" — and a block-hybrid build can now be sized against a measured
  ~7 s/step ceiling, not a guess.
- **Targeted reducers: fsync serve path + opendir snapshot cache —
  SCOPED Phase 17 (2026-08-15).** The §4i per-op table refined:
  fsync 388 ops/step (deterministic) @ 6.0→14.2 ms growing across
  reps (host-I/O-bound signature) + opendir 4.1k @ ~260 µs (tight,
  pure in-daemon) = 71/77/82% of pytest-step serve; everything else
  is already slim (lookup 13 µs, flush 0.9 µs). Four items, ordered
  measure-first: 17-M census stage sub-timers (record-only), 17-F1
  tmpfs-store decision cell (config-only — splits durability-bound
  from mechanics-bound), 17-F2 deferred Tier 2 group commit (opt-in;
  OWNER SIGN-OFF — edits the Phase 4 durability contract), 17-O
  per-dir opendir snapshot cache (version-keyed invalidation,
  semantics-preserving). WRITEBACK_CACHE re-examined and
  evidence-parked (write side: 3320 ops / 6 ms / 1.4 MB per step —
  nothing to aggregate). Pre-registered ceiling: Σserve 4.8–7.9 →
  ~1.4 s/step, pytest step → ~16–16.5 s, residual 3.3× → ~2.2×, the
  remainder being block-hybrid's measured ~7 s/step territory.
  Spec: docs/superpowers/specs/2026-08-15-agentvfs-phase17-fsync-opendir-reducers-design.md.
  **LANDED 2026-08-15 (gate17 22/22; §4j):** F1 was decisive — the
  fsync share is host durability I/O end-to-end (tmpfs: 388 ops →
  5 ms vs 2.3–5.5 s; step wall → 16.6 s). 17-F2 deferred Tier 2
  landed opt-in (`AGENTVFS_DEFER_FSYNC_MS`, owner-approved contract
  edit): fsync serve 2.6–3.2 s → 4–10 ms/step on a DISK store,
  pytest step medians 20.1 → 17.1 s, checkpoints unaffected.
  17-O opendir cache: −90% on the synthetic sweep dig but 65% hit
  rate on the real one → −8…−18% serve, fails the pre-registered
  −70% ship bar — stays opt-in, default off (the Phase 15 outcome
  class). 17-A attrs memo (the 17-M stage tables' redirect:
  probe_attrs was 47% of opendir serve): −67% probe_attrs, −32%
  opendir serve, unconditional. Residual now ≈ 2.3× vs agentenv —
  the transport + guest-kernel half, block-hybrid's measured ~7
  s/step ceiling. Companion: the phase's proptest seed exposed a
  pre-existing ZERO_HASH inode-id collision (dir/special aliasing);
  fixed via kind-tagged derivations, regression pinned. Combined
  dig (§4k, combo-ab.sh, out/p17-combo-ab): the stacked number is
  measured, no longer extrapolated — pytest step 20.07 → 16.20 s,
  Σserve 5.80 → 2.22 s, residual 2.19× vs agentenv. In-daemon
  serve is now 12.7% of step wall: the daemon-serve lever is
  exhausted; the residual is op count (153k/step, unchanged) ×
  the transport + guest-kernel per-op half. Phase 18 fork: cut op
  count at the source — guest-side entry/attr cache timeouts (1 s
  by default since the v6/v7 record; gate15's "caching 0" was
  dig-local) or block-hybrid (the in-guest page cache absorbs this
  op class; ~7 s/step ceiling).
- **Guest-side cache TTL decision cell — SCOPED Phase 18 (2026-08-15).**
  The §4k floor attacked at the source: the guest's own dentry/attr
  caches, held at 1.0 s since the v6/v7 record
  (`AGENTVFS_FC_FUSE_TIMEOUT` already plumbs boot + restore —
  config-only, no daemon code, no contract edit, hence no sign-off
  gate for the dig itself). Cacheable classes ≈ 37% of the 153k
  ops/step (lookup 38k, getattr 19k, readdirplus in the mix); flush
  21k and the 361 MB read stream are not cacheable here. 3 arms × 3
  reps round-robin (TTL 1/30/300 s), census + both Phase 17 reducers
  on every cell, `ttl-ab.sh` → `out/p18-ttl-ab`. Pre-registered ship
  bar: −25% pytest-step op count at t300 AND −15% step wall AND
  clean rc_validation; t30 marks the knee (≥80% of the win at the
  smaller staleness window). Coherence: safe by construction in the
  linear shape (the guest self-invalidates its own mutations; a
  restore replays the same generation the captured caches describe);
  the rollback/branch staleness window pre-exists at 1.0 s and only
  scales with TTL — rider: rollback-exercising shapes keep ≤1 s
  until a notify/post-restore-cache-drop followup. A miss
  strengthens the block-hybrid case with a measured page-cache
  ceiling rather than an asserted one. Any default change is a
  follow-up phase with its own gate (rollback-under-TTL dig +
  gate14 stash/pop replay at the candidate TTL).
  Spec: docs/superpowers/specs/2026-08-15-agentvfs-phase18-guest-cache-ttl-design.md.
  **LANDED 2026-08-15 (§4l): decisive MISS, lever perf-refuted.**
  t300 vs t1 medians: ops 153.6k → 151.2k (−1.6% vs the −25%
  bar), lookup −9% the only mover (all >1 s-interval re-access ≤
  3.4k ops/step), getattr +5% (kernel readdirplus-pick shift),
  wall −2.4% (§4f noise), rc clean 9/9; t1 cells reproduce the
  §4k on-arm band. The 153k ops/step are FIRST-TOUCH-dominated —
  the guest caches have almost no re-access to absorb, at any
  TTL. Default stays 1.0 s; no gate (nothing ships). The §4k
  fork resolves: block-hybrid is the remaining structural lever,
  premise now measured — its page cache also only absorbs
  re-access, so the win must come from killing the per-op FUSE
  round trip on first-touch traffic (metadata locality + batched
  block fetches), which the ~7 s/step ceiling on this workload
  already bakes in.
- **Block-hybrid comparison arm — SCOPED Phase 19 (2026-08-15;
  reopens the recorded Track-B non-goal as a MEASURED OPTION, not
  a direction change — spec under owner review before any build).**
  New evidence licensing the reopening: every fs-side lever is
  measured out (§4h mq, §4i census, §4j–k fsync/opendir reducers,
  §4l guest caching) and the 2.19× residual is first-touch op
  volume × per-op transport — the cost class only a block
  transport removes. The erofs-analysis Placement-A blocker is
  answered by role: the image is a PER-CHECKPOINT DERIVED
  ARTIFACT (CAS stays source of truth; mutable state never
  touches the block device), not the live export. Three
  spike-grade items: 19-S0 tree→ext4 build cost (mke2fs -d; kill
  bar: full build > 10 s), 19-S1 FC virtio-blk RO attach + stock
  guest mount with the gate17 listing-hash oracle (the vendored
  FC fork has the File-backend block device + update_disk_image
  live-swap hook; no host kernel modules needed), 19-S2 the
  fsdig8 decision cell — overlayfs lower=/dev/vdb + tmpfs upper
  (1.4 MB/step writes) vs the §4k 16.2 s config; ship bar:
  pytest-step median ≤ 10 s (≥70% of the gap to agentenv's
  7.41) + content oracle. 19-D semantic wiring (upper harvest,
  image-swap rollback, shared-image fork) is funded only by an
  S2 ship and gets its own gates.
  Spec: docs/superpowers/specs/2026-08-15-agentvfs-phase19-block-hybrid-arm-design.md.
  **LANDED 2026-08-15 (§4m): S2 SHIPS — the block transport closes
  the residual.** S0: full ext4 build 3.6 s warm vs the 10 s kill
  bar. S1: image content-identical to the virtio-fs serve (52.8k
  files, 15.7k links, mtimes 0/50; sole delta /lost+found). S2
  (3+3, out/p19-s2-block-ab): pytest step **7.01 vs 17.33 s
  median (−60%)** — under the ≤10 s bar and AT the agentenv
  7.41 / null 8.05 parity frame; whole-run 59.6 vs 72.1 s (the
  9–12 s checkpoint verbs are RAM-dominated, arm-independent).
  The §4k/§4l attribution confirmed by removal: first-touch op
  volume × FUSE round trip was the residual. Caveats: block-arm
  verbs vacuous (no CAS write-back), no rollback/fork wiring,
  image build on no verb path — 19-D (semantic wiring + gates)
  decides whether the arm becomes a mode; **owner decision
  2026-08-15: PARKED as the recorded comparison point** (the
  residual question is answered — transport-bound; revisit on a
  product need). **REVISITED 2026-08-17 (owner product need) —
  Phase 24 feasibility spikes ALL PASS; fund recommendation with
  the owner**: spec
  docs/superpowers/specs/2026-08-17-agentvfs-phase24-block-hybrid-design.md.
  The 19-D design settled by measurement: overlay root
  (RO base image + small RW upper image, both virtio-blk),
  state triple per checkpoint = (RAM snap, CAS root, sparse
  upper copy); host-side debugfs state-merge harvest into the
  working tree at checkpoint (VM paused); image generations
  advance only at VM boundaries (symlink repoint at boot/
  restore/fork). S-a: three-way harvest oracle byte-identical
  over 68,348 entries + metadata sidecar exact (whiteouts,
  opaque dirs, hardlinks, xattrs, chown; scripts/spike/p24-*).
  S-b: Full snapshot with drives 601 ms, load 10 ms on the
  vendored fork (persist carries block-device state), restore
  consistency + generation rebinding green; measured contract:
  snapshot/load is the FIRST config call on a restore FC. S-c:
  full build through the real CAS read path 6.8 s cold / 4.9 s
  warm (store_materialize 3.9/1.9 s + mke2fs ~2.9 s), inside
  the 10 s kill bar. New findings for the record: lower-dir
  rename is EXDEV on the stock guest kernel
  (CONFIG_OVERLAY_FS_REDIRECT_DIR unset — a loud semantic gap,
  deficit ledger §5); the merged overlayfs VIEW truncates file
  mtimes to ms while the image stores full ns; debugfs rdump
  loses symlink mtimes + hardlink groups (p24-rdump-fix.py
  restores both unprivileged). Phase 25 (gated implementation)
  + Phase 26 (gate24 comparison, pre-registered bars incl. the
  reset-shape pricing of the no-live-rollback deficit) follow
  the owner fund decision.
- **Guest page-cache elision from the RAM image** (Phase 11 deferred; Phase 12
  confirmed out of scope) — **CENSUS 2026-08-17, REFUTED on economics**
  (measurement-only, no gate: scripts/spike/page-cache-census.sh +
  src/agentvfs/examples/page_census.rs). No existing run held the corpus
  (the mechanism gates' snap.mem files are initramfs RAM over ≤0.03 MiB
  stores), so the spike booted the real agent-state shape — FC 2 vcpu /
  4096 MiB, nydusd over the fsdig8 pack, non-DAX, asprefault=0 for clean
  classes — warmed it with the trajectory's own opening shape (git ops,
  grep sweep, env activation, python -m pytest collect, testing/ tree
  sweep, the 129 MB mirror-wheel read), took a Full snapshot, and
  classified every 4 KiB page: all-zero / matches a 4 KiB-aligned block of
  the packed rootfs (tails zero-padded — exactly what a cached page holds)
  / unmatched. Light warm: reconstructible 34.9 MiB of 4 GiB (0.9%; guest
  Cached cross-check 37 MB), 30.1 MiB of it under the default DAX marks
  (the window already elides those) — 4.8 MiB left outside. Heavy warm:
  171.7 MiB (4.2%; Cached 180 MB), 133.5 MiB outside the marks — but
  128.8 MiB of that is the one-shot wheel read (lz4-incompressible, cold
  within minutes in a real dig); the durable working-set cache is ~40 MiB.
  Economics: the capture-side win is bounded by first-capture bytes — the
  incremental split already inherits unchanged pages from the parent
  manifest, so repeats are free — and it rides the exec-streamed split OFF
  the frozen path (Phase 11 S1). The restore-side cost is serialized uffd
  refaults at ~7.2 µs/page (12 pages/fill, 86 µs mean — the p20-f5
  census) on exactly the pages the child re-touches, paid per fork child
  (Gate 10: ~3 per window). ~135 MiB elided ⇒ ≤ tens of ms saved once at
  capture vs ~250 ms per restore — net negative on the speculation shape
  that motivated it; the artifact-byte saving (~130 MiB first-capture) is
  already lazily unfetched when children don't re-touch (gate9e: 22%
  fetch). Verdict: **NOT FUNDED** — DAX took the durable marked share,
  dedup took the repeats, lazy fetch took the transfer; what remains is
  small and restore-cost-dominated, and it would re-couple RAM-restore
  correctness to fs-checkpoint reachability ("changes what RAM image
  means") for ms-class gains. Scope: the agent-state fixture shape
  (≤4 GiB cli workloads); OSWorld-scale desktop guests unmeasured.
  Caveats: content-match is a lower bound (guest-written copy-ups aren't
  in the source tree); asprefault=0 zeroed the free pool — with the cells'
  default pre-fault, stale free pages retain cached content (still
  byte-correctly elidable, still near-free under compression); per-class
  compressed estimates use the recorded 4 KiB-unit mem-half model (Phase
  20 S0), not the exact artifact encoding.
- **Recorded product gaps**: no cross-store merge (Gate 10 spike; merge is M3
  file-apply over vsock); all cross-host latencies loopback-stamped (Gates
  8/9.5/9.7/9e/12-T2 — byte counts topology-faithful, no real-network numbers);
  threat-model hardening (seccomp/namespaces, parser fuzzing) declared, not
  gated.
- **Hygiene**: gate11's dormant S3 arm has a latent capture-boundary bug —
  never run gate11 with a mapped-ram-capable `QEMU_BIN`; Gate 12 T1 supersedes
  it.
- **External technique survey — overlaybd portable wins (2026-08-15).**
  containerd/overlaybd's sbimg doc surveyed against the measured record here.
  Transport-level wins are NOT portable — Phase 19 priced and parked them
  (§4m): block transport / no metadata round-trips is the parked arm;
  stateless serving and no-copy-up writes are already held at the fs layer
  (single-file CAS offset records; Gate 8.5 chunked writes); a merged O(1)
  index is refuted as a suspect (§4i); serve-side coroutine concurrency
  (PhotonLibOS) is refuted on the FUSE serve path (§4h — serve is 12.7% of
  wall post-17). Three portable candidates, none funded:
  - **Seekable compression for the mutable CAS (SCOPED Phase 20,
    2026-08-15 — pending owner review).** The agentvfs
    object store keeps raw chunks (no compressor in `src/agentvfs`; test
    blobcache configs all `compressed:false`). ZFile-style small,
    independently addressable compressed units would cut the store metric,
    the dragonfly cross-host fetch bytes (Gates 8/9.5), and mem.pack.
    DAX tension resolved in the spec: pack records were never per-file
    DAX-able; §4g's non-DAX matrix is the nydus base side, untouched.
    lz4/zstd already in Cargo.lock via vendored nydus utils. Identity
    stays plaintext-keyed; opt-in `version "3\n"` stores, default off.
    Spikes: 20-S0 ratio/CPU (kill <25% both halves), 20-S1 §4k serve-path
    A/B (kill on regression past the §4f band), 20-S2 gate9.5/9e wire
    bytes.
    Spec: docs/superpowers/specs/2026-08-15-agentvfs-phase20-cas-compression-design.md.
    **20-S0 LANDED 2026-08-15 (§4n): PASS, not killed** — fs half (real
    fsdig8 rootfs, 3,010 MB) lz4 −45.0% / zstd-3 −57.4% at 128 KiB units
    (64 KiB within 0.3 pt → 128 KiB picked); mem half (150 MB real
    anonymous working set) lz4 −85.0% / zstd-3 −92.0% at 4 KiB units;
    fallback 9.1% fs / 0% mem; decomp 2.3–6.5 GB/s per core = 6–18× the
    dig read rate. zstd-3 goes into S1 for both halves.
    **20-S1 implementation LANDED 2026-08-15 (gated, default off):**
    `AGENTVFS_STORE_ZSTD` at creation → version "3\n", zstd-3 128 KiB-unit
    c-records, plaintext-hash identity, encode post-dedup in both write
    funnels, decode at read_object_from/open_blob/pread_chunk/MemStore/
    adopt; 361/361 green (incl. kill-during-append recovery cells on both
    halves). **20-S1 dig LANDED 2026-08-15: PASS, ships gated-off** —
    pytest step 16.53 vs 16.18 s median (+2.2%, inside §4f); per-
    checkpoint store delta −74% on real dig RAM (643–737 MB vs
    2.6–2.8 GB); cost isolated to the c1 baseline dump (+22.2 s, writer-
    thread-serialized compression; levers: hasher-thread compression or
    lz4-for-mem); verb latencies + c2–c4 neutral. 20-S2 RE-SCOPED: FS
    bundle carries compressed bytes free; the mem fetch artifact
    re-serializes plaintext (fixed-length CHUNK_RECORD_LEN offset
    arithmetic) — the mem wire win needs an artifact-v2 (landed as F2
    below).
    **20-F1 LANDED 2026-08-15: the c1-dump caveat closed and flipped to a
    net win** — hashers lz4-encode page records off the writer thread
    (mem codec lz4 via the algo byte; fs stays zstd-3): c1 baseline dump
    5.4 vs 10.4 s (2× faster than uncompressed), verb walls −16 s/run;
    store delta −61%/checkpoint at lz4 (vs −74% zstd — the ratio/latency
    tradeoff). 363/363.
    **20-F2 LANDED 2026-08-15 (artifact-v2):** compressed stores export
    verbatim c-records + a lengths table ("avsnp2\0\0" magic; v1
    byte-identical on plain stores); ChunkArea prefix-sum offsets replace
    all six fixed-stride sites; fetch auto-detects; adopt re-encodes at
    the target's own encode point (mixed plain-target adoption tested).
    The mem wire win now rides the store ratio (−61%/−74%).
    **20-S2 LANDED 2026-08-16 (gate9.5/9e fabric re-run, same-HEAD
    plain/zstd pairs, gate9e with GATE9E_REGRESS=0): SHIP, both bars.**
    gate9.5 12/12 both arms: cold fetch = whole artifact 169,479,204 →
    126,026,494 B (**−25.6%** wire; the artifact is verbatim store
    records, so store-mem reduction is the same −25.6% → bar 20.5%);
    warm fetch 7,591,443 → 4,570,535 B (**−39.8%**); origin requests
    42→32 cold, 14→8 warm (fewer 4 MiB pieces); latencies flat-to-better
    (split 725→524 ms, export 301→147 ms, fork 5786→5416 ms). gate9e:
    mem.pack 131,751,110 → 90,650,713 B (store −31.2%); fault-driven
    cold fetch 31,118,292 → 15,522,664 B (**−50.1%**, xpeer −50.2% vs
    the 0.8× bar of 24.9%) — the wire beats the store ratio because the
    fault-touched working set compresses better than the whole image
    (the incompressible 64 MiB marker pages are barely touched); origin
    /snap- requests 25→16; cold resume 9.4→9.6 s (budget 15 s,
    loopback-stamped). Mem codec here is lz4 per 20-F1's algo byte.
    Gate-script fix (not product): gate9e f3's tearing walk was v1
    fixed-stride; on a v2 artifact it mis-strided into mman/mtail and
    the serve died at startup parse (still loud, nothing fabricated) —
    the walk is now layout-aware (v2 lengths table; validated to the
    byte against a real 31,512-record artifact), f3 green on both
    layouts. Bar-watch flag RESOLVED 2026-08-16 (owner-stamped, gate9d-D4
    precedent): warm_serve_adoption's 2% trickle bar re-budgeted to 5% —
    four samples across the pairs 0.89 / 2.00 / 2.02 / 2.19% (one fail per
    pair, alternating arms, no compression correlation; the 9.7
    guest-nondeterminism trickle). A broken adoption fetches ~100% of
    cold, so 5% loses no discrimination; the mandatory verdicts
    (pre-warm all-present, marker sha, VERIFY_OK) carry the check.
    gate9-7's identical check 7 re-budgeted with it (same mechanism, no
    flake samples on that harness — preventive).
    **20-F3 LANDED 2026-08-15 (write-heavy dig, fsdig8wr instance):**
    content oracle PASS (one WR_READBACK hash across 6 cells); pytest
    step firmed +1.9% (no regression beyond §4f); WR copy +8.4% (zstd
    write cost, expected); **WR readback +14.8% — first measured decode-
    path cost** (per-128 KiB-read record re-read + re-decompress) → the
    pre-registered decoded-chunk-cache decision fires (20-F4).
    Fixture gotcha recorded in §5: the FC trajectory is baked into the
    image; new trajectories are new instances.
    **20-F4 LANDED 2026-08-15 (decoded-chunk cache, 32-entry FIFO):** WR
    readback +14.8% → +8.0% (+1.4 s per 538 MB cold compressed read —
    real but small; further levers recorded: cache sharding, guest
    readahead). Oracle PASS; c1 dump 5.16 vs 10.05 s, verbs 25.9 vs
    41.0 s, store −58%/checkpoint with the payload in-store. **Phase-20
    verdict: no regression surviving §4f against −61%/−74% store bytes
    and −15 s/run verb walls.** Pytest step across three clean runs:
    +2.2% / +1.9% / +5.1% (the F1-run +11.5% was its one serve-noise
    outlier, §4f).
    gate9d r4 re-pinned 348 → 366 across the phase (edits in; stamped
    commits are owner's).
  - **fs-path touched-set prefetch (REFUTED on paper 2026-08-15 — no
    spike needed).** The hint machinery exists on the memory path
    (memserve `prefetch_hints` / thint / Phase 12 big-run prefetch); the
    fs analog would warm the cache with the touched-file set at
    rollback/fork. Three independent bounds say it cannot pay: (i) the
    20-S1/F1 census: read serve is 80–105 ms of the ~16.5 s pytest step
    (0.5–0.6%) on BOTH arms — zeroing ALL of it (impossible: the FUSE op
    still crosses) is a 0.6% ceiling, under the §4f floor; (ii) the
    unselective superset lever already landed and measured marginal —
    §4e blobcache `prefetch_all`: ~7% fs-step / ~3% wall with a boot CPU
    tax, opt-in; a touched-set variant narrows the tax, not the ceiling;
    (iii) §4l: the op floor is first-touch-METADATA-bound, which data
    prefetch cannot touch. Closed without code.
  - **Compact merged index as roadmap-L0.2 input (candidate, spec input
    only).** overlaybd production data (~16 B/record, <300 KB index for
    >50 GB images) is evidence a merged compact index stays resident at
    depth; feeds the L0.2 open fork (CAS-format spill vs separate on-disk
    structure) and rollback cost over long checkpoint chains. Not a build
    item by itself.
  - Coroutine/thread-pool concurrency — RESOLVED 2026-08-15 (measured
    out; no build). The FUSE serve path was refuted earlier (§4h mq;
    serve is 12.7% of wall post-17). The one remaining site, memserve_fc's
    uffd handler, is serial by construction ("two uffds, one handler" —
    resolve → chunk read/decode → UFFDIO_COPY per fault on one thread),
    and the reset-shape census (out/p20-f5-reset-census) sized it:
    6.3–6.6k faults/restore, ~12 pages/fill, 86 µs mean fill (max
    0.53 ms), Σfill 543–632 ms per restore against rollback verbs of
    0.33/0.39/1.26 s — fills largely overlap post-restore compute, and
    two of three rollback walls already sit at the ~0.40 s agentenv
    parity frame. A 2–4-thread fill pool (coroutines are overkill at
    86 µs × 6.5k) caps at ≤0.5 s/restore on this ~270 MB re-touch
    workload; the ceiling scales with re-touched working set (~7.7 s at
    4 GiB). NOT FUNDED — revisit if large-memory restores become hot.
  - Security rider: the doc's block-interface attack-surface argument
    (Kata #12203 page-accounting bypass) adds weight to the already-recorded
    threat-model hardening gap (declared, not gated).

## Memory-Snapshot Path — Optimization Backlog (2026-08-08; ALL FOUR LANDED 2026-08-08)

From the agent-state baselines warmup sweep (5 arms × 3 shapes on
pytest-5631, `benchmarks/agent-state/baselines-config.md` §7b): with snapshot
sizes comparable to AgentENV-fc, agentvfs-fc checkpoint is ~1.0–1.25 s vs
~0.41–0.65 s and rollback ~0.94 s vs ~0.40 s. The fs layer itself is not the
cost (fs commit 7–9 ms, fs rollback 21–26 ms). The four levers, in order of
measured headroom (post-landed numbers in baselines-config.md §7b note g):

1. **Dirty-range-driven incremental split** — `memsnap split_firecracker`
   walks + hashes all 2 GiB of guest pages per checkpoint (~4 s, post-resume)
   while the adapter issues `snapshot_type: Full` (~1 s). Firecracker exposes
   `GET /vm/dirty-memory-ranges` (KVM dirty log; the exact API AgentENV's Diff
   snapshots use). Split should hash only dirtied pages → checkpoint time and
   store both become O(dirty), matching the CAS dedup that already makes
   unchanged pages free in bytes.
2. **Memserve-based restore** — rollback currently mmap-loads the raw
   `snap-*.mem` file (516–567 ms load). The userfaultfd memserve path
   (`memserve_fc.rs`, gate9d-tested) can serve pages lazily from the CAS pack
   → restore becomes O(working set), not O(image).
3. **Drop the raw mem file after split** — memory is currently stored twice
   per checkpoint (raw sparse mem file for rollback + deduped chunks in
   mem.pack). With (2) in place the raw file is redundant; deleting it removes
   the double write and makes the recorded store metric honest.
4. **Warm-pool the FC+nydusd pair** — agentvfs-fc rollback cold-spawns
   nydusd + Firecracker per rollback (403–604 ms of the ~0.94 s). AgentENV
   hides the same cost with a warm microVM pool (pool low_watermark=2).
   Harness/infra fix, no design change; narrows rollback to fs-rollback +
   load only. (Landed FC-only: a pre-spawned daemon on the live store either
   recover-truncates the active daemon's unfsynced appends — the f785819
   hazard — or breaks the commit chain past one restore via a read-only
   parent open; the daemon spawns at claim as the store's sole RW owner,
   which is exactly the rollback's discard semantics.)

## Expected Progression

```text
spike (boot / staleness envelope)                [done]
-> vendor nydus                                  [done]
-> core port + format v2                         [done]
-> single-file storage engine                    [done]
-> impl FileSystem: one nydusd                   [done]
-> boot + mutate + durability contract           [done]
-> control plane + live rollback                 [done]
-> SANDBOX FORK (memory + filesystem, Track A)   [done — the deliverable]
-> performance gate (C1 realized, closed by 7.5) [done — re-run 7/7]
-> chunked writes (8.5)                          [done — Gate 4 re-run 11/11]
-> dragonfly + cross-host fork (8)               [done — Gate 8 17/17]
-> mem CAS (9a) · cross-host fetch (9.5)         [done — 12/12 each]
-> uffd runtime COW (9b) · cross-host serve (9.7)[done — 12/12, 13/13]
-> FC device (9c) · FC mem CAS+COW (9d) · FC x-host (9e) [done — 44, 43, 20]
-> speculative-chess VM fork (10)                [done — 67/67]
-> memsnap latency (11)                          [done — 16/16 ×3]
-> fork-window latency (12)                      [done — 16/16 ×3]
-> virtio-fs DAX window (13)                     [done — gate13 14/14; §4g recorded, matrix stays non-DAX]
-> rename-stable identity (14)                   [done — 325/325, gates 2/4/9d; followup 2026-08-15: same-kind same-path-after-rename collision closed — salt-on-live-collision mint probe at all 7 runtime mint sites; red→green pinned; 348/348, gate9d r4 344→348]
-> multi-queue serving (metadata round-trips)    [done — gate15 8/8 + QEMU drain; perf refuted, §4h; default 1]
-> residual attribution dig (16)                 [done — gate16 17/17; §4i: mm refuted, op-count confirmed, split measured]
-> targeted reducers: fsync path + opendir cache (17) [done — gate17 22/22; §4j: fsync = host durability I/O; 17-F2 deferred Tier 2 + 17-A attrs memo landed opt-in (step 20.1→17.1 s); 17-O cache perf-refuted on the real dig; §4k stacked dig: step 16.2 s, serve 12.7% of wall, residual 2.19× — daemon-serve lever exhausted, op-count floor reached]
-> guest cache TTL decision cell (18)           [done — §4l: refuted on the real dig (−1.6% ops at t300 vs −25% bar); op floor is first-touch-bound; block-hybrid is the remaining lever]
-> block-hybrid comparison arm (19)            [done — §4m: S2 SHIPS (pytest step 7.01 vs 17.33 s, −60%, at the agentenv/null frame); S0/S1 passed; arm PARKED by owner decision — the comparison point is the record; 19-D revisit on product need]
-> block-hybrid semantic option (24)           [spec + feasibility spikes done 2026-08-17 — S-a harvest fidelity / S-b drives snapshot+rebind / S-c builder 4.9–6.8 s all PASS; FUND recommendation pending owner review]
-> block-hybrid implementation (25)           [landed 2026-08-17 per the 24 spec §4: agentvfs.block config (default off), debugfs upper harvest into CAS at checkpoint (fs-arm-parity normalized roots), async content-keyed image builder + ensure_image verb, AGENTVFS_FC_BLOCK=1 adapter (symlink-bound drives, state-triple uppers, overlay initrd); 412/412 + clippy; §6 cell-1 amended to id-normalized root equality; Phase 26 = gate24 A/B]
-> block-hybrid comparison gate (26)         [done — gate24 6/6 PASS (run4): wired block pytest step 7.07 s vs fs-best 17.30 s (the S2 bar survives wiring), trees matched normalized ×3 both digs; WR copy step 1.5–2.2 s vs 18.9–19.8 s (~10×, bigger on write-heavy as projected); reset dig clean both arms (rollback 275 vs 393 ms); forks 4/4 ×2 both arms; corrections recorded in spec §8: physical-stability rule + sync-point checkpoints; §4p record]
-> REDIRECT_DIR + cross-host child gate (27) [done 2026-08-17 — owner call landed: vmlinuz-dax builds CONFIG_OVERLAY_FS_REDIRECT_DIR=y (block arm defaults to it; kbuild overlay.ko pairs the initrd; stock-kernel block boots fail loud); p27 PASS: lower-dir rename OK + rename-back, regression cell green (pytest 7.05 s in the 7.07 frame), harvest refuses trusted.overlay.redirect LOUDLY (reconstruction into CAS priced, unfunded); fsdig8 fixture re-baked post-annotate-fix (c1–c3); gate25 PASS (run3): child mints image@R from a fetched store copy + the pack — cold mint 6.7 s, reconstruction root byte-exact, 626-entry /testbed manifest identical image-vs-CAS; fetch priced 2.82 GB full store (≈39 MB fs-only); §4q record]
-> redirect reconstruction + inverse harvest + warm fabric (28) [done 2026-08-17 — lean phase, no spec: harvest reconstructs lower-dir renames as CAS renames (the fs-arm rename_dir shape: delta move + base-prefix anchor, prefix-mapped whiteouts, loud on unresolvable) — fs-rename parity test identical trees + p28 e2e PASS (real kernel redirect: 0 content re-ingest, 25 moved entries byte-exact in image@R1); upper_restore inverse harvest = file-granular restore into OFFLINE uppers (boundary contract; debugfs sif @sec/hex-extra + symlink-cmd lessons encoded); p29 warm cross-host fork PASS + blackout control (RAM token crossed only as mem.pack CAS chunks, load 23 ms, resume-to-proof ~1 s; follow-up: a memsnap tail-extract verb makes the vmstate pure-CAS); gate24 re-baselined run5 PASS 6/6 on vmlinuz-dax + refreshed fixture (block 7.14 s vs fs 17.14 s, WR 1.6–1.8 vs ~19 s, rollback 271 vs 412 ms, forks 4/4×2); 419/419]
-> tail-extract + wired restore + in-place rollback (29) [done 2026-08-18 — lean phase, no spec: memsnap extract-tail closes p29's last impurity (child's vmstate regenerates from the fetched store's mtail, cmp-verified — p29 run3 PASS, pure-CAS end to end); restore_path WIRED (POST block/restore_path → BlockShared builder view; adapter restore_paths at the rollback/fork rebind) — p30 caught the journal bug: debugfs does not replay jbd2, so a killed VM's needs_recovery upper let the next kernel mount replay the stale journal OVER the restore's edits (rm/write reallocating a journaled inode) — e2fsck -fy now runs first (p30 run2 PASS, cold-boot proven, dir target HTTP 500); tree_delta.rs + rollback{include_delta} = the §5-ledger-1 in-place live rollback: the CAS swap carries the replay manifest computed IN MEMORY (pre/post-swap visible maps — no extra store walk) and the GUEST replays ops through its own overlay (cp -a/rm/ln -s off the RO control plane — kernel-coherent, zero host ext4 surgery) — p31 run2 PASS: 164 ms total vs the 271 ms VM-restore envelope (verb 7 ms; guest oracle bad=0, 61,847==61,847 count parity; R3 == R1 with tree_delta ∅ both ways); DAX page-cache census (§5 item 4 priced): marked content 0.0 MiB in the guest RAM image (1 conda + 3 usr pages) vs 38.3 MiB non-DAX, guest Cached −38 MB, residual = 133.5 MiB unmarked (128.8 the one-shot wheel read) — missing dax_window_size_mib reproduced non-DAX exactly (engagement control); 426/426 + clippy]
-> xattr-lossless manifest + in-place rollback option, priced (30) [done 2026-08-18 — lean phase, no spec: the manifest is lossless (xattr sets compared identity-free — inode-id re-mints are not changes; create ops carry (name,hex); the guest's sxattr sync sets exactly the op's set AND removes leftovers — p31 run4 PASS 166 ms); AGENTVFS_FC_ROLLBACK=inplace ships the §5-ledger-1 mechanism as an adapter option (pause → CAS rollback include_delta → resume → RBCHUNK'd manifest → driver apply_rb_manifest through the live mount, RBAPPLIED endpoint): fs arm 31/35/31 ms (Gate-5 class ~10× under the 262–500 ms restore envelope — no replay needed), block arm correct end-to-end (reset dig 26/26, 0 rc) but priced at 460/488/1875 ms — RESTORE STAYS DEFAULT for this shape (tail pre-checkpoint ~400–460 ms flat: the block arm's CAS lags the upper and must materialize the tail the restore path discards for free; apply 3.3 ms/op via the FUSE control plane, 424 ops → 1.4 s — a batched fetch verb is the recorded optimization); cells caught three real bugs: rollback missing from the asblocksync sync-point (tail invisible to the pre-checkpoint harvest), the delta engine's base-blindness (the WorkingTree is an overlay over the immutable RAFS base — base-covered paths emitted delete instead of base-restore; the engine now probes the base per before-only path, tombstones kept in overlay_map), and the tty ~4095 B line cap (manifest now RBCHUNK-chunked); 428/428 + clippy]
-> block-arm image GC (31)                  [done 2026-08-18 — lean phase, no spec: POST /api/v2/agentvfs/block/gc_images {keep:[hex]} → AgentVfs::block_gc_images → BlockShared sweep — the images_dir's base-<hex>.img + uppers/upper-<hex>.img accumulate forever but are all DERIVED (CAS is the truth; a swept image rebuilds on demand via ensure_image ≤7 s, and the sweep never touches store objects so a rollback to a swept generation still works, paying only a rebuild); keep set = live ref heads (list_refs) ∪ caller keep (the lineage birth anchor — the physical-stability rule); only positively-identified content-keyed names are candidates (upper.img/base.ext4 symlinks, .build-*/.copy-*/.staging-* in-flight, .cache/.harvest-work, upper-fresh-* all kept by construction); report {kept, swept, bytes_freed} at st_blocks×512 (sparse-real footprint); tests/block.rs::block_gc_images_sweep covers kept/swept/keep-pin/untouched/fs-reject; 429/429 + clippy]
-> RAM-free checkpoints + apply priced (32)  [done 2026-08-18 — lean phase, no spec: AGENTVFS_FC_CKPT=fs (gated on AGENTVFS_FC_ROLLBACK=inplace — a pure-inplace lineage) captures ONLY the fs commit per checkpoint (both arms ride the checkpoint verb, now flush_all_dirty-first to match the DEVICE_STATE ordering — a no-op on block), skipping snapshot/create + the memsnap split; the state triple collapses to the CAS root, mem_base stays at the last RAM manifest, serve/uffd-restore/fork refuse a RAM-less label loudly — reset dig 26/26, 0 rc both arms: fs-arm checkpoints 24/21/35 ms (vs 338–781 ms RAM-inclusive, ~10–30×), block-arm 204/379/395 ms (harvest-bound; the 9–12 s §4m RAM half gone), rollbacks unchanged (fs 32–43, block 507–1821 ms); candidate 2 PRICED: the block in-place apply is ~3 ms/op (424 → 1268 ms, the dominant cost) and dropping copy2's redundant _copyxattr is perf-NEUTRAL (1261 vs 1268) — the apply is per-file-content-fetch-bound (lookup+open+read through the RO control plane), so the real lever is a batched fetch verb (one pack streamed over virtiofs = synthetic-file serving in the overlay/RAFS path; the ~375 KB/s serial FIFO can't carry bulk content) — designed, deferred, micro-opt reverted; 429/429 + clippy]
-> batched-fetch rollback pack (33)           [done 2026-08-18 — lean phase, no spec: rollback_with_delta assembles every content op's bytes + restore metadata host-locally into ONE in-memory pack served SYNTHETICALLY at /.agentvfs-rbpack (lookup/getattr/open/read intercepts on a reserved inode — never the table/WT/commit; assembly failure withdraws the pack + propagates); the guest reads it in one stream and applies locally (manifest still drives op order; delete-only deltas → per-cp fallback). The first two digs EIO'd the pack open after ONE valid lookup: nine diagnostic digs (dispatch request trace: 1 LOOKUP, 0 follow-ups; guest kretprobes: fuse_lookup_name → −EIO pre-iget, fuse_invalid_attr never called) proved the reply HEADER carried −EIO with the handler provably Ok — the fuse-backend-rs Vfs ROUTER's convert_inode rejects any backend inode > VFS_MAX_INO (2⁴⁰−1) and answers EIO on the spot (u64::MAX then 1<<62 both illegal; the v1 failure had been misfiled as a kernel sentinel). Fix: RB_PACK_INO = (1<<40)−1 (= VFS_MAX_INO; stateless (fs_idx<<56)|ino round-trip). Final clean dig 26/26, 0 rc, pack=1 on all three content rollbacks: 553/533/1675 ms vs pre-pack 460/488/1875 — only ~11% on the 424-op rollback: the streamed 150 KB read replaces 424 control-plane fetches, but the fetch was just ~0.4 ms/op of the ~3 ms/op — the apply is guest-syscall-bound (python per-op + os.sync), so §4t stands (restore stays block default); next lever = compiled guest apply helper, unfunded. 432/432 + clippy; tests/rb_pack.rs (assembly/metadata, base+overlay content, delete-only→None)]
-> freeze-point verbs + apply-helper verdict (34) [done 2026-08-18 — lean phase, no spec: the 33 rerun CAUGHT a latent nondeterministic harvest corruption — the block arm's checkpoint/tail harvest (host debugfs on the paused upper) reads jbd2 home blocks, and the asblocksync os.sync() COMMITS but never CHECKPOINTS the journal (jbd2 checkpoints on unmount/freeze/space-pressure only), so with the dig's constant appenders the image is seconds-stale in patches: run1 crashed 19/26 (pack-restored ticker log had binary at offset 10), rerun2's c1 delta silently DELETED three live pre-c1 files (harvest dead_slots=3; the kept upper-<<c1>.img shows dir slots naming unallocated inodes + whole recent subtrees absent; the gate24 run-2 c2 "churn" dead slot was this class, mis-attributed). Fix: the sync point is now a FREEZE point — the driver FIFREEZEs the upper sb (initrd move-mounts it to /mnt/rwupper) before checkpoint/fork/rollback ATVERBs and thaws on the GO (finally-covered); ext4_freeze → jbd2_journal_flush ⇒ home blocks == fs state by construction. Verified 8/8 clean reset digs (out/p34-freeze-fix-{1,2,3}, p34-rbapply-{1,2,3}, p34-bisect-noechooff, p34-python-apply-split; the sole post-fix failure is the dropped echo-off experiment): dead_slots=0 everywhere, zero coverage content failures, harvest counts deterministic (72/1497/1698), freeze cost ~0–70 ms/verb. The §4w helper lever landed and was MEASURED OUT: rbapply.c (static, baked at /opt/agentstate/rbapply, driver-preferred, AGENTVFS_FC_RBAPPLY=0 A/B knob, rbapply_test.py host cases) does the 424-op apply in 10–19 ms guest-side vs python's 11–17 ms — the §4v "~3 ms/op python" was the serial transport window (RBCHUNK pacing + tty echo of the ~51 KB manifest + the 50 ms log poll = the host-side apply_us; guest thaw→done is 54 ms at c3), never the apply. Lever REFUTED (kept, opt-out). Residual re-attributed at c3 (~1.71 s): tail ~395–421 ms (upper sparse copy ~148 + debugfs parse ~206–233 + CAS apply ~42–62; harvest.copy_ms/apply_ms now ride the verb response) + verb ~413–458 ms + manifest serial transport ~1.1 s at 424 ops. Next levers recorded unfunded: manifest-over-pack (op-order section rides the pack; kills the serial manifest) and incremental harvest / reflink copy for the tail; §4t stands (restore default) meanwhile. tty echo-off tried once, hung the serial protocol once (GO undelivered), bisected out — unnecessary given the split lines. 432/432 + clippy; store_dump --root]
-> CAS seekable compression (20)              [done — §4n: S0 ratios pass (−57% fs / −92% mem); S1 ships gated-off (step +2.2% inside §4f; store −74%/checkpoint); F1 hasher-thread lz4 (c1 dump 5.4 vs 10.4 s — 2× faster than uncompressed); F2 artifact-v2 (wire inherits the store ratio); F3 write-heavy dig (content oracle PASS; pytest firmed +1.9%); F4 decoded-chunk cache (readback +14.8%→+8.0%); S2 fabric re-run 2026-08-16 — gate9.5 wire −25.6% cold/−39.8% warm, gate9e −50.1% cold-fetch vs mem.pack −31.2%, both past the 0.8× ship bar; f3 tearing made v2-layout-aware. Verdict: no regression surviving §4f against −61%/−74% store bytes and −15 s/run verb walls; 366/366]
-> writable DAX (21)                         [done — gate21 16/16 + gate13 14/14 (B4/B5 inverted): mark never lapses, scratch-backed RW mappings, commit-time ingestion, in-place rollback re-materialization, StateBlob v3 writable re-map; base-fallback + attr fixes from the gate's first run; commit +23–31 ms per 1 MiB dirty; 377/377]
-> exact DAX-window dirty tracking (22)      [done — gate22 10/10: KVM dirty bitmap on the window memslot (fetch-and-clear verb), re-dirty gap closed, grant-only skips exact; 380/380]
-> ranged CAS ingestion, v4 identity (23)    [done — gate23 22/22: manifest-body-hash identity (store "4\n"/"5\n"), copy_up-minted predecessor makes every commit ranged; A/B SHIPS — 10 ms vs 111 ms over-idle at 256 MiB/4 KiB bursts; save_state never fetches (snapshot deadlock + bitmap-only-dirt loss closed); 405/405]
-> manifest-over-pack, pack v2 (35)          [done 2026-08-18 — lean phase, no spec: the §4x residual's biggest leg was the manifest's serial transport (~1.1 s at 424 ops — RBCHUNK pacing + tty echo + log poll vs a 54 ms guest-side apply). v2 wire: "RBPK" magic + version + the op-order section (kind+path per op, deletes included, apply order) ahead of the v1 content entries; delete-only deltas pack (op section alone), only an empty delta serves no pack. delta.pack_manifest gates the adapter's RBCHUNK channel off; the driver synthesizes its op list from the pack (v1 parse kept for older daemons); rbapply drives from the op section. Measured ×3 (26/26, 0 rc, 0 content failures, dead_slots=0): ZERO RBCHUNK lines; apply_us 1159–1259 → 50–51 ms FLAT; block in-place rollback 464–498 ms — at the restore envelope's upper edge (§4t is now a coin-flip, not a verdict); the tail harvest (~410 ms) is ~85% of the wall and is THE remaining block-arm lever (incremental harvest / reflink copy). fs-arm regression dig clean (rollbacks 31–37 ms). 432/432 + clippy]
-> incremental harvest + sparse-extent copy (36) [done 2026-08-18 — lean phase, no spec: the §4y tail (copy ~148 + parse ~210 + apply ~50 ms) died: sparse_copy rides SEEK_DATA/SEEK_HOLE (the 512 MB upper is ~15–30% allocated; copy 144–167 → 9–52 ms; reflink recorded N/A — /mnt/disk is ext4), and the harvest got an incremental baseline — per-inode change key (i_generation, nlink, size, mtime s+ns, ctime s+ns; ctime-ns load-bearing since utimens rewinds mtime) + content-hash reuse (no dump, no re-hash on a key match), consulted only when the live upper's host (dev,ino) AND the fs UUID match and dropped on any failure (take()-before-use). Measured ×3 (26/26, 0 rc, 0 content failures, dead_slots=0): tails 395–430 → 208–332 ms; block in-place rollback 464–498 → 279–407 ms — AT/UNDER the restore envelope's 271 ms floor, before counting the restore's RAM scaling: §4t's default FLIPS on this shape (in-place wins on wall AND keeps process continuity). The ls/stat walk stays O(n) (per-inode fresh keys are the correctness floor); reuse hits 66/1491/1507 on the rb tails. two_checkpoint_accumulation asserts reused 0→2 across k1→k2 with fs-arm parity intact; harvest_time_probe prints the walk/dump split on a captured upper. Ticker-probe seq flap on the in-place arm recorded as the surviving-process signature (pre-existing probe-shape class, not gated). 433/433 + lib clippy]
-> in-place default flip + gate24 re-baseline (37) [done 2026-08-18 — lean phase, no spec: §4z's flip landed — the adapter's _rollback_inplace_enabled() defaults TRUE on the block arm (AGENTVFS_FC_ROLLBACK=restore opts out; the fs arm keeps the restore default; blast radius swept: exactly gate24's c46-on — gate25/p27 are linear, p29–p31 standalone, gate14 fs-arm). Verified by a no-env block reset dig (out/p37-flip-block: 26/26, 0 rc, rollbacks inplace 380/296/274 ms with RAM-bearing checkpoints — Diff split ~7.6–7.9 s post-verb is the fork-capable lineage's price; CKPT=fs stays the pure-inplace fast path). gate24 re-baselined on the post-Phase-34 freeze-point capture path (OUT=/mnt/disk/agentstate/gate24-p37-rebaseline, PASS 6/6; fsdig8/fsdig8wr fixtures re-baked first — they still had pre-freeze drivers): cell2 block pytest-step median 7.09 s vs fs-best 17.44 s (bar ≤10 s; normalized trees match ×3); cell3 WR step 1.7–2.0 s vs 18.7–19.7 s, one WR_READBACK hash; cell46 = the flipped default in situ — block in-place rollback median 321 ms vs fs restore 394 ms, walls 107.5 vs 121.7 s; cell5 forks 4.7/16.1 s vs 4.9/29.1 s. Ticker probes went mode-conditional: the in-place GO carries lin:inplaceN (the mode must ride EVERY rollback GO — a VM restore rewinds the driver's memory and re-pins the flag from the GO it wakes to), annotate's rollback_verifies emit expect_inplace survived|orphaned (survived: the pre-ticker lives, log rewound to the checkpoint prefix — first line "0" or empty — and growing; seq dropped: the counter's skip past the prefix IS the continuity signature, recorded in vals. orphaned: the post-ticker lives but its log was deleted — absent, or reborn on the next tick with a first line past 0). Reset fixture +6 keys, linear/fanout byte-identical; both gate arms' probes all-ok (c46-on survived/orphaned, c46-off alive/dead). fc_fixture.sh now re-annotates when annotate.py or the frozen trajectory is newer than the baked steps (inject-time-only baking was the v5 stale-driver class one layer up). SURFACED, recorded, not fixed: the FS arm's in-place opt-in has a latent process-survival gap — p35's coverage already showed tickers dying around the root swap (ungated, unnoticed); this phase's fs-arm probe dig scored it (ticker procs dead post-swap → correctly red under orphaned/survived; one pytest exec SIGBUS rc=-7 on the second replay — non-resident pages of served binaries faulted across the generation swap). The block arm's apply writes through the mounted overlay (kernel-coherent), so the flipped default is unaffected; fs keeps restore. mmap/generation continuity under the fs-arm swap is the recorded lever if fs in-place is ever to flip. 433/433 + clippy — no lib changes]
-> fs-arm in-place swap continuity (38)    [done 2026-08-18 — lean phase, no spec: the §4aa hazard closed. The p32 spike (scripts/spike/p32-fs-inplace-continuity.sh + p32probe.c) rode live probes through TWO in-place swaps — mmap×4 (rewound-same-size / deleted / 15 MB overlay lib / base binary), cwd-sit, chroot'd exec-loop (the dig's SIGBUS victim class), a served-binary ticker — and named the classes: the mass generation bump's invalidation STORM was the systematic killer (the dig's dead tickers + getcwd ENOENT + exec SIGBUS); the deleted-mmap fallback_blob was already correct; the rewound-log NUL holes are the 1 s entry/attr window's stale-i_size appends (recorded, not fixed — virtiofs has no notify channel in this stack; AGENTVFS_FC_FUSE_TIMEOUT=0 closes it at cache prices). The fix = the Phase 5 spec's documented precise refinement: swap_tree split into swap_rebuild + policy; rollback()/branch_select() keep the conservative bump-all (dead guests), rollback_with_delta bumps exactly the delta's paths (the changed set the block arm's apply already trusts byte-exactly); PLUS the swap-orphan sweep — overlay-backed nodes whose paths leave the new tree were live FOREVER (mark_deleted rides guest unlinks only; the table bound silently broke per rollback) — now swept deleted-and-draining (DAX-scratch excluded: the Phase 21 machinery owns those; three dax.rs cells caught the over-broad first cut). Measured: fs-arm in-place digs ×3 = 26/26, 0 rc, ticker probes 18/18 (pre-fix 5/6 dead per dig), walls 35–48 ms (same class); block-arm regression 26/26 0 rc; p32 PASS. gate9d r4 re-stamped 380→434 (Phases 25–37's +53 drift + this +1). Spike-side gremlin recorded: the spike's own ticker vanishes mid-exit ~half the runs with no report — daemon forensics showed zero errored reads, a signal witness saw nothing (initrd console/job-control artifact, NOT the product; the dig's production-shape tickers are 18/18). 434/434 + clippy]
-> optional: kata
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
