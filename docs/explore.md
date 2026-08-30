# AgentVFS as a Writable Branchable Layer over RAFS

- Status: research sequence complete through p72 (2026-08-28). The p56–p63 capture arc closed with the armed-bundle flip LANDED (block-arm defaults: `AGENTVFS_FC_LIVE` + lazy_build + capture_dir; p57's `AGENTVFS_FC_ASYNC_HARVEST` opt-in; gate24 STAMPED #8; the p53/p58 veto CLOSED on evidence; p63 falsified the residual-drain hazard). The p64–p71 latency/store-scaling arc then closed the checkpoint side: the KVM dirty-page contract is the fs-arm default (LOG_SHMFD-union restore-sound); the index stack is two-tier .idx tables + heads-only snap (p65–p68); meta.log gets operator compaction (p69); sibling mem-writers ride the append epoch (p70); and the fs-arm checkpoint's store-mutation half lands post-resume (p71 async land, default-on — gate v26 reset checkpoints below agentenv). p72 (owner-directed, fs-arm op counts, block arm off the table): census-detail sizing landed (chain records + lookup-depth histogram on the census stream); A1 (FOPEN_NOFLUSH) REFUTED by the WRITEBACK_CACHE negotiation — surfacing that the guest mount has run writeback cache against the Phase-4 contract all along (VfsOptions::default() overrides the backend's init() exclusions); A2 (no_opendir) LANDED default-on (−10.3% ops, opendir's 21%-of-serve class eliminated, wall −3.1% suggestive). p73 (2026-08-29) then took the two priced levers: B1 (the compound read-only open — vendor opcode + guest kernel patch) LANDED and flipped default-on the same day (`AGENTVFS_COMPOUND_RO=0` opts out; the fs-arm kernel defaults to `vmlinuz-compound`): −19.5% ops, wall −8.5% median, the −≥8% bar met; a three-hop debug arc — the Arc<FS> delegation gap, the out_argvar payload-length return, the filemap_add_folio locked-folio contract — each pinned by probe before fixing; C (vring adaptive polling) LANDED opt-in (`AGENTVFS_VRING_POLL_US`; serve −23%, wall −5.6% median). The same-day consumer sweep certified the flipped config (§4bg: reset/fanout compound engagement in every daemon lifetime; gate25, p27, gate24 6/6 all PASS), and gate14 v27 re-baselined the matrix on the p71–p73 stack (§3f: 64/64 PASS, head-to-head vs carried agentenv-v25 17/40 → **21/40** — pylint linear ck flips (7/8), the first fanout-ck wins (pytest 0.95, sphinx 0.90), pytest reset ck 0.81 holds the v26 flip at full scale; verb medians v27/v25 0.994 — the levers cut exec-phase ops, verbs neutral by design). The agent-state matrix record: v25 full-matrix re-baseline (8 instances × 3 arms; storage law 3.0× marginal for agentvfs; head-to-head 17/40); v26 (p71) flips the subset to 5/6 checkpoint rows for agentvfs. Per-phase outcomes live in the Research Sequence / Decision Gates below and in baselines-config §4 (evidence §4ag–§4be; matrix gates §3b–§3e); open items are in “What Remains Open” (p60c async copy-back shelved pending owner sign-off).
- Branch baseline: `explore` at `0c5d218`
- Original: revision 4 (2026-08-01), superseding revisions 1–3; condensed revisions 2026-08-16, 2026-08-19, 2026-08-23 (Status bullet, resolved-history, and the Expected Progression ledger folded to pointers), 2026-08-28 (status through p71; the p64–p71 arc added; Phase 39/40 entries and the negative-dentry saga condensed — full text of every prior form in git history), 2026-08-28 (second same-day revision: status through p72 — the fs-arm op-count arc), 2026-08-29 (status through p73 — the compound-RO + vring-poll landings)
- Keeps decisions, results, and open items; evidence chains and per-phase detail in `docs/superpowers/specs/` (dated specs through Phase 27, plus the Phase 24/42/56 dated specs) and gate scripts in `scripts/`. Phases 28+ were lean (no spec) — this file and baselines-config §4 are their design record.

## Decision

AgentVFS is the **writable, branchable, checkpointable layer** inside a Nydus virtio-fs daemon — Nydus owns cold immutable data and the virtio transport, AgentVFS everything mutable; the filesystem half branches by reference, not copy.

```text
guest  ──virtio-fs──▶  nydusd  ──▶  agentvfs        (mutable, branchable)
                                    ├─ ObjectStore  (writes)
                                    └─ RafsSuper    (immutable base, lazy)
```

Eight decisions (revisions 1–4):

1. **AgentVFS is the writable layer, not a whole filesystem.** RAFS read-only by construction; nydusd's writable slot = `PassthroughFs` over a host directory; AgentVFS replaces it.
2. **Skip `OverlayFs`.** Implements `fuse_backend_rs::api::filesystem::FileSystem` directly, `RafsSuper` as its own base — no second union engine, no second whiteout model.
3. **Vendor, don't submodule.** Nydus sources copied into `src/vendor/nydus/`, provenance recorded.
4. **Two snapshot tracks, one gate.** Track A (virtio-fs, semantics-first) vs Track B (block device, snapshot-first), to a decision point, not sequenced. Resolved 2026-07-30: **Track A passed**; Track B never needed — sanctioned fallback only, on VMMs that already have virtio-fs. (Block shape later returned as a *measured option* — Phases 19, 24–38.)
5. **One daemon.** Composes into the vendored nydusd as `FsBackendType::AgentVfs`; API socket = control channel; vhost-user backend carries the device-state override.
6. **Single-file CAS.** One append-only data file + one append-only metadata file per sandbox; branch, fork, and rollback are offset records.
7. **EROFS-over-fscache parked in Phase 9** → analyzed and **not adopted in any form** (2026-08-02, `docs/erofs-analysis.md`).
8. **File granularity is the goal; sandbox fork is its delivery vehicle.** For Firecracker: Track A — a new virtio-fs frontend device in the VMM — not Track B; block-level COW abandons the file-granular claim and duplicates AgentENV (overlaybd over ublk, memory snapshots included).

Rejected: exporting an AgentVFS FUSE mount through `virtiofsd`/`PassthroughFs` — two userspace filesystem layers, proves nothing.

## Research Question and Value Claim

Can a running sandbox be forked in milliseconds and near-zero bytes — memory and filesystem together — via a writable AgentVFS layer over an immutable RAFS base that also provides file-granular checkpoint, rollback, and branch semantics at acceptable overhead?

The claim: **fork a running sandbox — memory *and* filesystem — in milliseconds and near-zero bytes, then checkpoint, branch, and roll back its filesystem at file granularity, on a lazy-loaded immutable base.** Each half useless alone: VMM snapshot without CAS branching costs *N* images for *N* children; CAS branching without VMM snapshot boots every child cold, re-deriving in-memory state. File granularity is the load-bearing adjective — block COW cannot restore one clobbered file or branch one directory; that space is occupied. `docs/SpeculativeActions.pdf` needs exactly this — fork, explore, commit or discard.

Primary metrics: time and bytes to fork the *N*th sandbox; physical bytes for *N* forked vs *N* independent sandboxes; resume-to-first-useful-work vs cold boot; rollback and checkpoint latency. Latency is a **budget, not a goal**, measured against **stock nydusd RAFS** (the only overhead this project controls); native ext4 + virtio-blk a reference point — reported, not competed with.

## Verified Implementation Facts (Phase 0, 2026-07-28; pinned trees)

- **QEMU** (11.0.91 pinned; system 8.2.2 sufficed except mapped-ram): `vhost-user-fs.c` implements full migration; `SET/CHECK_DEVICE_STATE_FD` in `vhost-user.c`; backend support the only gap; internal-migration only (`vuf_is_internal_migration` hardcoded true).
- **Nydus** (`e3190057`): present — transport, `RafsSuper`, remote/P2P backends, `block_device.rs`, `block_uffd.rs` (Firecracker-compatible uffd); absent — DEVICE_STATE support in nydusd, any writable CAS layer.
- **The pinned crates already expose device state** — `vhost 0.15.0` messages 42/43 + the DEVICE_STATE protocol bit; `vhost-user-backend 0.21.0` defaulted `set_device_state_fd`/`check_device_state` (Unsupported). No dependency patch needed; the work is deciding what to serialize.
- **virtio-fs has no notification queue** (hiprio + N request queues only). Host-initiated invalidation timeout-driven, not push — survivable: guest negotiates AUTO/EXPLICIT_INVAL_DATA, observes host mutations in ~2 s under stock 5 s timeouts. Residuals: attr/data caches expire independently (torn view — Phase 5's atomic-invalidation requirement); mmap'd pages stale regardless of timeouts.
- **Spike (Gate 0)**: stock nydusd + QEMU 8.2.2 + RAFS (ubuntu:24.04) boots; hardlinks/FIFOs/sockets/symlinks survive RAFS; `user.*` xattr survives (answered in Phase 1); host mutation guest-visible in ~2 s, torn attr/data view.
- **Kata**: nydusd integration for QEMU/Cloud Hypervisor only (no Firecracker); SaveVM rides QMP migrate. Decision: QEMU directly; Kata cleared as deployment target 2026-08-19 — QEMU and Firecracker included directly.
- **AgentENV precedent**: 33k-line Rust reimplementation of the overlaybd LSMT format; `SandboxBackend` pause/snapshot/fork with terminal-vs-recoverable capture-error distinction; rootfs via ublk. Model for the crate: reimplement the format in Rust, not link C++.
- **Existing C++ AgentVFS**: 21k src / 13.6k test LOC; high-level libfuse adapter; `WorkingTree` flat map. Format gaps — hardlinks, xattrs, special files — fixed once in the Rust port (format v2); whole-file blobs later via chunked writes (Phase 8.5).

## Vendoring Policy (summary)

Copy into `src/vendor/nydus/` (`rafs`, `storage`, `service`, `api`, `utils`, `upgrade`, `nydusd`); SPDX headers verbatim; provenance in `src/vendor/nydus/README.md` (upstream `e3190057`, copy date, file list, every local modification); copy only what is reachable; local changes in marked blocks (sync checker enforced); `thirdparty/nydus` for reference/diffing, never a build input. Licensing compatible (Apache-2.0 / BSD-3-Clause); NOTICE attributes the vendored code. `nydus-image` invoked as an external binary.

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

Resolution order: WorkingTree delta (tombstones) → WorkingTree base → RafsSuper. Base reads via `BlobDevice` (chunking, caching, prefetch, remote backends); writes copy up into WorkingTree and land in ObjectStore.

Design constraints: the inode table (nodeid + generation + FORGET refcounting, rename/unlink of open nodeids, readdirplus reference handout) — new work, top risk. Generation counter: runtime state, bumped on mutation, never stored (stored would break dedup or never update). Branch selection explicit (cgroup routing meaningless across a VM boundary). Timeouts (`entry_timeout`/`attr_timeout`) explicit, never inherited from nydus's hardcoded 5 s. Rust for this crate only (vhost-user stack has no C++ equivalent; the backend is the security boundary parsing guest-controlled FUSE messages); C++ adapters, control plane, telemetry stay. Accepted cost — two CAS implementations — mitigated by the conformance oracle: identical blake3 root hashes from C++ and Rust for the same source tree (storage-layout-independent).

## Single-File CAS

One append-only data file + one append-only metadata file per sandbox — the shape of RAFS (blob + bootstrap), overlaybd (LSMT), and git packfiles. Commit = append payloads, fsync, append head record, fsync. Rollback appends a head record naming an older tree; fork one naming the same tree — all O(1). Crash recovery: length-prefixed checksummed records, data-before-metadata ordering, valid-up-to = last complete record. Consequences: dedup needs an explicit hash → offset index (same index chunk addressing needs); GC = compaction (rewrite live set, swap — starts offline); Track B gets easier. Landed Phase 2.5 as `pack_store.rs` behind `enum Backend {Dir, Pack}` ("pluggable storage trait" narrowed to an enum). Parked: exporting a checkpoint as a RAFS image.

## Snapshot: Track A Chosen (2026-07-30)

| | Track A (virtio-fs) | Track B (block) |
|---|---|---|
| Sandbox fork (memory + fs) | required | required |
| File-granular fs branch | yes | no — block-level |
| Guest-visible live rollback | yes (Gate 5) | no — swap the device |
| Snapshot mechanism | 2 trait overrides (landed) | works today |
| Firecracker | new virtio device (landed, 9c) | near-free |

Neither track could drop sandbox fork; the gate decided which *cost* to pay — Track A passed Gate 6 and everything after. **Atomicity binds both tracks**: memory image and filesystem checkpoint must name one instant (quiesce at `agentvfs_runtime_boundary()` → capture both halves → resume); a skewed pair is worse than a torn tree — it looks like success. Interface: AgentENV's `pause → snapshot → fork`, terminal-vs-recoverable capture errors. Gate 6 addition to Phase 0's record: QEMU also needs the dirty-logging handshake (`LOG_SHMFD` + `VHOST_F_LOG_ALL`), independent of DEVICE_STATE.

## Research Sequence

All phases complete through p71. Phases 0–40 below; p56–p71 in the arc sections that follow the gate ledger. House counts at p71: cargo 543/543, clippy clean, gate9d r4 pin 543. §-references point into `benchmarks/agent-state/baselines-config.md`.

### Foundation (Phases 0–12, 2026-07-28 → 2026-08-05)

- **Phase 0 — spike** (2026-07-28): three unknowns answered — stack boots;
  host mutation guest-visible ~2 s with attr/data tear; device state
  reachable, no dependency patch.
- **Phase 1 — vendor Nydus** (2026-07-29): workspace builds; `rafs_smoke.rs`
  proves `RafsSuper` + `BlobDevice` as a library.
- **Phase 2 — core port + format v2** (2026-07-29): ~4.5k LOC; hardlink group
  ids (write-through-group semantics), xattrs, special-file kinds, uid/gid;
  C++ reads v2; conformance oracles, property tests, fuzz targets.
- **Phase 2.5 — single-file CAS** (2026-07-29): pack engine (records,
  recovery, refs, compaction); 7-case crash matrix; dual-backend root-hash
  equality.
- **Phase 3 — FileSystem impl, one daemon** (2026-07-29): `vfs.rs` /
  `inode_table.rs`; nodeids never reused; explicit 1 s timeout defaults;
  `FsBackendType::AgentVfs` in vendored nydusd (marked blocks).
- **Phase 4 — boot + durability contract** (2026-07-29): three tiers —
  Visible (flush/release), Durable bytes (guest fsync → pack fsync),
  Committed (checkpoint = serialize + write_ref; SIGTERM/SIGUSR1 triggers) —
  WRITEBACK_CACHE off.
- **Phase 5 — control plane + live rollback** (2026-07-30): five apisock
  verbs (checkpoint/rollback/branch create/select/status); `swap_tree`
  rebuild with bump-all-live-generations for atomic invalidation.
- **Phase 6 — sandbox fork, Track A** (2026-07-30): save/restore_state
  carries the inode table *verbatim* with generations — resumed kernel
  trusts its caches; **layered pack store** (`parent_store` read-only,
  merged-index dedup, child-local refs) is the fork topology; DEVICE_STATE +
  dirty-logging handshake in nydusd. Capture = QMP `stop` → `migrate
  file:`; one stream carries RAM + the AgentVfs blob (memory↔fs pairing
  structural). Children get full private RAM copies (no stock-QEMU COW
  exists); the dedup claim was the filesystem half (RAM-side sharing is 9b).
- **Phase 7 — performance** (2026-07-30): claim side decisive; C1 readdir
  narrowing (4.4–9.0×) realized, **closed the same day** by Phase 7.5
  (prefix-range writable-tree iteration; single-pass `walk_children_inodes`
  replacing O(n²) `get_child_by_index`; by-nodeid readdirplus refs).
- **Phase 8 — Dragonfly + cross-host fork** (2026-07-31): parent pack copied
  inside the capture stop window (append-only, quiescent), transferred as
  the explicit ref push; children open it as `parent_store`. dfdaemon
  v1.4.5 Range requests bypass P2P unless `proxy.prefetch: true` — nydusd
  is Range-only, so only that flag makes the base distribute P2P.
- **Phase 8.5 — chunked writes** (2026-07-31): blobs > 1 MiB stored as
  deduped 1 MiB chunk records + manifest keyed by the whole-file hash;
  streaming write path, constant-bounded memory; logical object model stays
  whole-file (conformance oracle untouched).
- **Phase 9a — CAS-shaped memory snapshots** (2026-07-31): `memsnap split`
  parses the migration stream into deduplicated 4 KiB chunks in `mem.pack`
  + per-snapshot manifest (ramblock layout, page→chunk hashes, verbatim
  device tail, paired FS root); `memsnap join` regenerates a valid stream.
  Manifest v2 (bitmap + non-zero hashes): per-snapshot manifest 4.33 MB →
  ~1.3 MB.
- **Phase 9.5 — cross-host memory fetch** (2026-07-31): immutable
  per-snapshot export artifact (mman ‖ mtail ‖ distinct non-zero chunk
  records); target range-fetches only records its mem.pack lacks, each
  frame + checksum + re-hash verified. Live-`meta.log` died at the gate
  (dfdaemon completed tasks are immutable).
- **Phase 9b — uffd-served memory restore (runtime COW)** (2026-08-01):
  children boot page-light (`join --light`, `-incoming defer`); per-child
  `memsnap serve` (the child QEMU's parent — Yama) injects uffd MISSING
  registration via ptrace (CRIU compel-style), serves every guest fault
  from the CAS image. QEMU-postcopy died on the vhost PAGEFAULT veto + the
  rust-vmm mem-table echo gap. Clean-page sharing architecturally
  impossible with vhost-user + stock QEMU — realized as "1× in the store +
  Σ(per-child touched) resident".
- **Phase 9.7 — cross-host serve** (2026-08-01): 9b × 9.5 — fault-driven
  fetch: pre-warm manifest + tail; each local miss fetches the coalesced
  missing run (window 32 = 129 KiB), verifies, adopts, serves; bounded
  retry then loud serve death; content never fabricated. dfdaemon skips
  the scheduler for ≤ 4 MiB ranges (MIN_PIECE_LENGTH) — fault-granular
  batches go back-to-source.
- **Phase 9c — Firecracker, Track A device** (2026-08-02): in-tree
  virtio-fs frontend device (Firecracker fork, branch `virtio-fs-device`);
  DEVICE_STATE snapshot support; vendored nydusd backend unchanged; stock
  guest images intact (fork host-side only). FC restores memory over
  userfaultfd natively — the sanctioned hook 9b faked with ptrace on QEMU.
- **Phase 9d — FC memory CAS + native uffd COW** (2026-08-02): full-snapshot
  split; lazy restore via FC's cooperative uffd registration (inside
  SET_MEM_TABLE at snapshot/load). Load-bearing hazard arm: registration
  unset → unregistered-mapper hazard real on both VMMs — FC: backend
  restore-time ring access zero-instantiates the avail-ring page,
  destroying `used_event` (total device death); QEMU: content corruption
  (pre-snapshot write buffer reads back zeros). Both exact with the
  VMM-agnostic marked block set.
- **Phase 9e — FC cross-host serve** (2026-08-02): `memsnap serve
  --firecracker --fetch` — no serve-loop change; FC serve already resolved
  chunks through the `ChunkSource` indirection.
- **Phase 10 — speculative-chess on real VM fork** (2026-08-02):
  speculative candidates moved from cgroup subprocesses to forked
  Firecracker microVMs over the 9d machinery; deterministic engine shared
  host↔guest so the only variable is the fork mechanism. Merge is M3
  file-apply over vsock — the spike proved nydusd's pack store has no
  cross-store merge.
- **Phase 11 — memsnap latency** (2026-08-04): capture stays frozen
  (pre-copy/live capture rejected — would move fs-commit pairing onto a
  sliding dirty-round window). Landed: exec:-streamed split; parallel
  per-page hashing; mapped-ram format (synthetic conformance; live arm
  dormant on host QEMU 8.2.2); thint touched-set prefetch; fault
  readahead.
- **Phase 12 — fork-window latency** (2026-08-05): **T1** mapped-ram live
  on vendored QEMU 11.0.91 (`QEMU_BIN` override; 9a/9b flow re-run on it
  as regression). **T2** big-run prefetch: artifact-order missing runs
  floored/padded to > 4 MiB spans ride the scheduler (9.7 MIN_PIECE_LENGTH
  finding closed). **T3** warm pools: one-shot slots (drain + respawn —
  uffd registrations per-mm; FC can't re-load). Follow-up: `ChunkSource`
  is `&self` with internal synchronization — plan under the state lock →
  network GET unlocked → adopt+commit under the lock, condvar in-flight
  registry (Gate-12 head-of-line gone).

### Closing the fs-arm residual (Phases 13–23, 2026-08-13 → 2026-08-16)

Baselines left a ~3.3× step-time residual vs the agentenv/null frame; this
campaign attributes it piece by piece and spends the levers that pay.

- **Phase 13 — virtio-fs DAX window** (2026-08-14, gate13 14/14):
  shared-memory DAX window on the FC fork's virtio-fs device (memfd + own
  KVM memslot, outside the RAM image); vhost-user SHMEM_MAP/UNMAP;
  per-inode DAX on base regular files; daemon chunk→blob-offset map with
  content oracle; mapping-registry re-map at restore. Findings: (1)
  upstream fuse_dax deadlocks on inode eviction inside the virtio-fs
  completion worker (unfixed upstream) → ship
  `benchmarks/agent-state/kernel-dax/` (6.17.13 + async-removemapping
  patch), default for DAX runs; (2) copy-up flipping a marked file under a
  guest-cached S_DAX inode ENOSYSes all later reads → `copy_up` declines
  mutations of marked files (fail-fast EACCES); `dax_prefixes`/
  `dax_exclude_prefixes` scope the mark to read-hot trees; (3) restore
  needed the GPA re-allocation skip + spawn-before-send fix. A/B (§4g):
  steps neutral warm; interpreter startup −11%; baseline store −13.7%
  (marked page cache never enters the RAM image). Cold-boot follow-up
  **refuted the latency premise for a local backend**: DAX delivers store
  elision + interpreter start, NOT step latency; record matrix stays
  non-DAX.
- **Phase 14 — rename-stable identity** (2026-08-14): overlay identity =
  minted inode id (AVAT tag 4, `derive_inode_id(content, creation_path)`)
  not the path; rename does ZERO identity-table work; publishers run
  WT-publish + identity-table transitions in one identity-lock section;
  `link()` propagates the source id (group join O(1)). Mount-time
  migration mints wholesale (`format` marker); fork StateBlob v1→v2. Two
  suite-caught bugs fixed (tombstone-counting re-probe livelock; base
  nodes under synthesized virtual dirs). Follow-up 2026-08-15: same-kind
  same-path-after-rename collision closed — salt-on-live-collision mint
  probe at all 7 runtime mint sites.
- **Phase 15 — multi-queue serving** (2026-08-14, gate15 8/8; perf premise
  REFUTED, default stays 1): `--request-queues N` end-to-end (nydusd +
  FC); serve path rebuilt for real concurrency (direct
  `VhostUserBackend` impl — the crate's RwLock shim was a hidden second
  serializer; quiesce-flag drain + vring-guard rendezvous). Correctness
  all green (rename-exchange storm, migrate-mid-dig at N=4), but the
  latency claim failed measurement twice: synthetic parallel metadata
  1.25× SLOWER at N=4; real dig neutral at N=2. Knob stays for
  saturated-worker shapes.
- **Phase 16 — residual attribution dig** (2026-08-14, gate16 17/17):
  permanent off-by-default census (`AGENTVFS_CENSUS_DIR`): per-opcode
  count+serve-time timers on all 32 FileSystem methods, uffd fault/fill
  counters, 250 ms JSONL sampler, in-band step markers (setxattr on the
  mount root). Measured: pytest step = **157k FUSE ops** (lookup 25% /
  flush 14% / getattr 12%); Σ daemon serve ≈ 46% of the gap vs the
  null-parity frame; fsync + opendir ≈ 60% of serve time; **ZERO uffd
  faults on every exec step** — mm suspect dead in-window. Residual = op
  count × per-op cost: ~half in-daemon, ~half vhost-user transport +
  guest kernel.
- **Phase 17 — targeted reducers: fsync + opendir** (2026-08-15, gate17
  22/22): F1 tmpfs cell decisive — fsync share is host durability I/O
  end-to-end (388 ops → 5 ms tmpfs vs 2.3–5.5 s disk). 17-F2 deferred
  Tier 2 group commit landed opt-in (`AGENTVFS_DEFER_FSYNC_MS`,
  owner-approved contract edit): fsync serve 2.6–3.2 s → 4–10 ms/step on
  a DISK store; pytest medians 20.1 → 17.1 s. 17-O opendir cache
  perf-refuted on the real dig (65% hit rate vs the −70% bar) — opt-in,
  default off. 17-A attrs memo unconditional (−67% probe_attrs). Stacked
  (§4k): pytest step 20.07 → 16.20 s, Σserve 5.80 → 2.22 s, residual
  2.19× vs agentenv; in-daemon serve now 12.7% of step wall —
  **daemon-serve lever exhausted; residual = op count (153k/step) × the
  transport + guest-kernel per-op half**. Companion fix: proptest-exposed
  ZERO_HASH inode-id collision closed via kind-tagged derivations.
- **Phase 18 — guest-side cache TTL cell** (2026-08-15; §4l): decisive
  MISS, lever perf-refuted. TTL 300 s vs 1 s: ops −1.6% vs the −25% bar,
  wall −2.4% (noise). The 153k ops/step are FIRST-TOUCH-dominated — guest
  caches have almost no re-access to absorb at any TTL. Default stays
  1.0 s.
- **Phase 19 — block-hybrid comparison arm** (2026-08-15; §4m): reopened
  the recorded Track-B non-goal as a MEASURED OPTION — every fs-side lever
  measured out, and the 2.19× residual is first-touch op volume × per-op
  transport, the cost class only a block transport removes. Image =
  PER-CHECKPOINT DERIVED ARTIFACT (CAS stays source of truth). S0: full
  ext4 build 3.6 s warm vs the 10 s kill bar. S1: image content-identical
  to the virtio-fs serve (sole delta /lost+found). S2: **pytest step 7.01
  vs 17.33 s median (−60%)** — under the ≤10 s bar, AT the agentenv/null
  parity frame. **PARKED 2026-08-15 by owner decision** as the recorded
  comparison point; **REVISITED 2026-08-17 on owner product need** →
  Phase 24.
- **Phase 20 — CAS seekable compression** (2026-08-15/16; §4n): zstd-3/lz4
  small independently addressable units; identity stays plaintext-keyed;
  opt-in `version "3\n"` stores, default off. S0 ratios: fs −57.4%
  (zstd-3, 128 KiB units), mem −92.0% (4 KiB units). S1 ships gated-off:
  step +2.2% (inside §4f); store −74%/checkpoint on real dig RAM. F1
  hasher-thread lz4 for mem: c1 dump 5.4 vs 10.4 s — 2× faster than
  uncompressed. F2 artifact-v2 (verbatim c-records + lengths table)
  carries the ratio onto the wire. F3's write-heavy dig caught the first
  decode-path cost → F4 decoded-chunk cache. S2 fabric re-run: gate9.5
  wire −25.6% cold / −39.8% warm; gate9e cold-fetch −50.1% — SHIP, both
  bars. Verdict: no regression surviving §4f against −61%/−74% store
  bytes and −15 s/run verb walls.
- **Phase 21 — writable DAX** (2026-08-16, gate21 16/16): mark never
  lapses across copy-up; copy-up materializes a per-inode scratch file
  (`<store>/dax-scratch/`, fsync'd, wiped at mount) that all later
  mappings target (READ→RO, WRITE→RW); WRITE setupmapping accepted iff
  scratch-backed, else the loud EACCES stays. Dirty tracking conservative
  whole-file; commit ingests dirty scratches through the existing chunk
  funnel; save_state force-ingests + commits when anything is dirty (fork
  captures window content exactly); rollback re-materializes scratches in
  place under the swap_tree barrier. Costs: commit +23–31 ms per 1 MiB
  dirty; free when no marked file is written.
- **Phase 22 — exact DAX-window dirty tracking** (2026-08-16, gate22
  10/10): KVM dirty bitmap on the window memslot (GET
  `/vm/dax-window-dirty`, fetch-and-clear) — soft-dirty/pagemap never see
  KVM guest writes (EPT-side dirty bits), so the bitmap is the only
  correct source. Closes the re-dirty gap and grant-only whole-file
  ingest; mid-pass ingest error re-arms every live-write scratch
  (evidence re-created, not lost). Window-slot dirty logging costs
  nothing measurable.
- **Phase 23 — ranged CAS ingestion, v4 identity** (2026-08-16, gate23
  22/22; owner call on the Phase 22 deferral): tree names chunked content
  by the MANIFEST-BODY hash (`bman` tag over the existing body layout)
  instead of the whole-file stream hash — hazmat subtree-CV escape
  refuted on paper (the 12-byte `"blob"‖le64` prefix leaves every 1 MiB
  chunk boundary at input offset ≡ 12 (mod 1024), so no stored chunk value
  is a subtree CV of the prefixed stream). Store versions `"4\n"`/
  `"5\n"` (`AGENTVFS_STORE_V4`; old binaries fail closed). Splice
  re-hashes only bitmap-dirty chunks, reuses the rest from the
  copy_up-minted predecessor manifest. Two gate-caught bugs fixed (2 MiB
  fault granules broke the one-live-mapping precondition — attribute now
  returns file-offset spans; save_state's dirty fetch deadlocked against
  snapshot/create and then missed bitmap-only dirt — save_state now never
  fetches; a vhost-user-channel dirty query is the recorded unfunded
  escape). A/B: 9–10 ms vs 104–111 ms whole-file — SHIP.

### The block arm (Phases 24–38, 2026-08-17 → 2026-08-18)

The Phase 19 comparison point, funded on owner product need: keep CAS as the
source of truth, but serve the guest an overlay-root pair (RO base image +
small RW upper, both virtio-blk) so first-touch traffic gets in-guest page
cache and block transport. Phases 28–38 are lean; these entries are their
design record.

- **Phase 24 — block-hybrid semantic option** (2026-08-17; spec + feasibility
  spikes ALL PASS): overlay root; checkpoint state triple = (RAM snap, CAS
  root, sparse upper copy); host-side debugfs state-merge harvest into the
  working tree at checkpoint (VM paused); image generations advance only at
  VM boundaries (symlink repoint at boot/restore/fork). S-a: three-way
  harvest oracle byte-identical over 68,348 entries + metadata sidecar exact
  (whiteouts, opaque dirs, hardlinks, xattrs, chown). S-b: snapshot with
  drives 601 ms, load 10 ms. S-c: full build via the real CAS read path
  6.8 s cold / 4.9 s warm (10 s kill bar). Findings: lower-dir rename EXDEV
  on the stock guest kernel (CONFIG_OVERLAY_FS_REDIRECT_DIR unset); the
  merged overlayfs VIEW truncates mtimes to ms; debugfs rdump loses symlink
  mtimes + hardlink groups (`p24-rdump-fix.py` restores both unprivileged).
- **Phase 25 — block-hybrid implementation** (2026-08-17): `agentvfs.block`
  config (default off); debugfs upper harvest into CAS at checkpoint
  (fs-arm-parity normalized roots); async content-keyed image builder +
  `ensure_image` verb; `AGENTVFS_FC_BLOCK=1` adapter (symlink-bound drives,
  state-triple uppers, overlay initrd).
- **Phase 26 — comparison gate** (2026-08-17, gate24 6/6): wired block pytest
  step 7.07 s vs fs-best 17.30 s (the S2 bar survives wiring); trees matched
  normalized ×3 both digs; WR copy step 1.5–2.2 s vs 18.9–19.8 s (~10×
  write-heavy); rollback 275 vs 393 ms; forks 4/4 ×2 both arms. Corrections
  recorded: the physical-stability rule + sync-point checkpoints.
- **Phase 27 — REDIRECT_DIR + cross-host child** (2026-08-17): owner call —
  `vmlinuz-dax` builds CONFIG_OVERLAY_FS_REDIRECT_DIR=y (stock-kernel block
  boots fail loud); p27 PASS (lower-dir rename OK + rename-back; harvest
  refuses `trusted.overlay.redirect` LOUDLY — reconstruction priced,
  unfunded). gate25 PASS: child mints image@R from a fetched store copy +
  the pack — cold mint 6.7 s, reconstruction root byte-exact; fetch priced
  2.82 GB full store (≈39 MB fs-only).
- **Phase 28 — redirect reconstruction + inverse harvest + warm fabric**
  (2026-08-17, lean): harvest reconstructs lower-dir renames as CAS renames
  (delta move + base-prefix anchor, prefix-mapped whiteouts, loud on
  unresolvable); `upper_restore` = file-granular restore into OFFLINE
  uppers. p29 warm cross-host fork PASS + blackout control (RAM token
  crosses only as mem.pack CAS chunks, load 23 ms, resume-to-proof ~1 s).
  gate24 re-baselined run5 PASS 6/6 on vmlinuz-dax + refreshed fixture.
- **Phase 29 — tail-extract + wired restore + in-place rollback**
  (2026-08-18, lean): `memsnap extract-tail` makes the child's vmstate
  pure-CAS end to end (regenerates from the fetched store's mtail);
  `restore_path` verb WIRED (POST `block/restore_path` → BlockShared
  builder view). p30 caught the journal bug: debugfs does not replay jbd2,
  so a killed VM's needs_recovery upper let the next kernel mount replay
  the stale journal OVER the restore's edits — `e2fsck -fy` runs first now.
  `tree_delta.rs` + `rollback{include_delta}` = in-place live rollback: the
  CAS swap carries a replay manifest computed IN MEMORY (pre/post-swap
  visible maps — no extra store walk); the GUEST replays ops through its
  own overlay (cp -a/rm/ln -s off the RO control plane — kernel-coherent,
  zero host ext4 surgery). p31 PASS: 164 ms total vs the 271 ms VM-restore
  envelope; R3 == R1, tree_delta ∅ both ways. DAX page-cache census priced:
  marked content 0.0 MiB in the guest RAM image vs 38.3 MiB non-DAX.
- **Phase 30 — xattr-lossless manifest + in-place option, priced**
  (2026-08-18, lean): manifest lossless (xattr sets compared identity-free;
  the guest's sxattr sync sets exactly the op's set AND removes leftovers).
  `AGENTVFS_FC_ROLLBACK=inplace` adapter option (pause → CAS rollback
  include_delta → resume → RBCHUNK'd manifest → driver apply through the
  live mount): fs arm 31/35/31 ms (Gate-5 class — no replay needed); block
  arm correct end-to-end but priced 460/488/1875 ms — RESTORE STAYS
  DEFAULT for this shape (tail pre-checkpoint ~400–460 ms flat: the block
  arm's CAS lags the upper, must materialize what the restore path
  discards free; apply 3.3 ms/op × 424 ops — a batched fetch verb is the
  recorded optimization). Cells caught three real bugs: rollback missing
  from the asblocksync sync-point; delta-engine base-blindness
  (base-covered paths emitted delete instead of base-restore — the engine
  now probes the base per before-only path, tombstones kept in
  overlay_map); the tty ~4095 B line cap (manifest RBCHUNK-chunked).
- **Phase 31 — block-arm image GC** (2026-08-18, lean): POST
  `block/gc_images {keep:[hex]}` → BlockShared sweep. Images all DERIVED
  (CAS is the truth; a swept image rebuilds via `ensure_image` ≤ 7 s; the
  sweep never touches store objects — rollback to a swept generation pays
  only a rebuild). Keep set = live ref heads ∪ caller keep (the lineage
  birth anchor — the physical-stability rule); only positively-identified
  content-keyed names are candidates; report at st_blocks×512 (sparse-real
  footprint).
- **Phase 32 — RAM-free checkpoints + apply priced** (2026-08-18, lean):
  `AGENTVFS_FC_CKPT=fs` (gated on ROLLBACK=inplace — a pure-inplace
  lineage) captures ONLY the fs commit per checkpoint (verb now
  flush_all_dirty-first to match DEVICE_STATE ordering), skipping
  snapshot/create + the memsnap split; state triple collapses to the CAS
  root; serve/uffd-restore/fork refuse a RAM-less label loudly. fs-arm
  checkpoints 24/21/35 ms (vs 338–781 ms RAM-inclusive, ~10–30×);
  block-arm 204/379/395 ms (harvest-bound; the 9–12 s RAM half gone).
  Apply priced: per-file-content-fetch-bound (~3 ms/op through the RO
  control plane; the ~375 KB/s serial FIFO can't carry bulk content) — a
  batched fetch verb is the real lever; designed, deferred.
- **Phase 33 — batched-fetch rollback pack** (2026-08-18, lean):
  `rollback_with_delta` assembles every content op's bytes + restore
  metadata host-locally into ONE in-memory pack served SYNTHETICALLY at
  `/.agentvfs-rbpack` (assembly failure withdraws the pack + propagates);
  the guest reads one stream, applies locally. Nine diagnostic digs
  root-caused the EIO: the fuse-backend-rs Vfs ROUTER's `convert_inode`
  rejects backend inodes > VFS_MAX_INO (2⁴⁰−1) → RB_PACK_INO = (1<<40)−1.
  Result: 553/533/1675 ms vs pre-pack 460/488/1875 — only ~11%: fetch was
  ~0.4 of the ~3 ms/op — apply is guest-syscall-bound, so restore stays
  block default.
- **Phase 34 — freeze-point verbs + apply-helper verdict** (2026-08-18,
  lean): the Phase 33 rerun CAUGHT a latent nondeterministic harvest
  corruption — the harvest (host debugfs on the paused upper) reads jbd2
  home blocks, and asblocksync `os.sync()` COMMITS but never CHECKPOINTS
  the journal, so with constant appenders the image is seconds-stale in
  patches (run1 crashed 19/26; rerun2's c1 delta silently DELETED three
  live files). Fix: the sync point is now a FREEZE point — the driver
  FIFREEZEs the upper sb before checkpoint/fork/rollback ATVERBs, thaws on
  the GO (ext4_freeze → jbd2_journal_flush ⇒ home blocks == fs state by
  construction). Verified 8/8 clean reset digs: dead_slots=0, harvest
  counts deterministic, freeze ~0–70 ms/verb. The compiled-`rbapply`
  helper lever landed, MEASURED OUT (10–19 ms guest-side vs python's
  11–17 ms — the "~3 ms/op python" was the serial transport window, never
  the apply); refuted, kept opt-out (`AGENTVFS_FC_RBAPPLY=0`).
- **Phase 35 — manifest-over-pack, pack v2** (2026-08-18, lean): biggest
  remaining leg = the manifest's serial transport (~1.1 s at 424 ops). v2
  wire: `"RBPK"` magic + version + op-order section (kind+path per op,
  deletes included, apply order) ahead of the v1 content entries; the
  RBCHUNK serial channel dies; the driver synthesizes its op list from the
  pack (v1 parse kept for older daemons); rbapply drives from the op
  section. Measured ×3: ZERO RBCHUNK lines; apply_us 1159–1259 → **50–51
  ms FLAT**; block in-place rollback 464–498 ms — at the restore
  envelope's upper edge. Tail harvest (~410 ms) = ~85% of the wall, THE
  remaining lever.
- **Phase 36 — incremental harvest + sparse-extent copy** (2026-08-18,
  lean): `sparse_copy` rides SEEK_DATA/SEEK_HOLE (the 512 MB upper is
  ~15–30% allocated; copy 144–167 → 9–52 ms); the harvest got an
  incremental baseline — per-inode change key (i_generation, nlink, size,
  mtime s+ns, ctime s+ns; ctime-ns load-bearing since utimens rewinds
  mtime) + content-hash reuse, consulted only when the live upper's host
  (dev,ino) AND fs UUID match, dropped on any failure. Measured ×3: tails
  395–430 → 208–332 ms; block in-place rollback 464–498 → **279–407 ms —
  AT/UNDER the restore envelope's 271 ms floor** before counting the
  restore's RAM scaling: the restore-vs-in-place default FLIPS on this
  shape (in-place wins on wall AND keeps process continuity). The ls/stat
  walk stays O(n) — per-inode fresh keys are the correctness floor.
- **Phase 37 — in-place default flip + gate24 re-baseline** (2026-08-18,
  lean): the adapter's `_rollback_inplace_enabled()` defaults TRUE on the
  block arm (`AGENTVFS_FC_ROLLBACK=restore` opts out; the fs arm keeps the
  restore default). Verified by a no-env block reset dig (26/26, 0 rc,
  rollbacks 380/296/274 ms with RAM-bearing checkpoints — the Diff split
  ~7.6–7.9 s post-verb is the fork-capable lineage's price; CKPT=fs stays
  the pure-inplace fast path). gate24 re-baselined on the post-freeze
  capture path (PASS 6/6; fixtures re-baked first — still pre-freeze
  drivers): block pytest-step median 7.09 s vs fs-best 17.44 s; WR step
  1.7–2.0 s vs 18.7–19.7 s; block in-place rollback median 321 ms vs fs
  restore 394 ms (walls 107.5 vs 121.7 s); forks 4.7/16.1 s vs 4.9/29.1 s.
  Ticker probes mode-conditional: the in-place GO carries `lin:inplaceN`
  on EVERY rollback (a VM restore rewinds driver memory, re-pins the flag
  from the GO it wakes to); `expect_inplace survived|orphaned` recorded
  (survived: pre-ticker lives, log rewound to checkpoint prefix, seq
  dropped — the skip past the prefix IS the continuity signature;
  orphaned: post-ticker lives, its log deleted).
- **Phase 38 — fs-arm in-place swap continuity** (2026-08-18, lean): the
  p32 spike (`scripts/spike/p32-fs-inplace-continuity.sh` + `p32probe.c`)
  rode live probes through TWO in-place swaps (mmap×4, cwd-sit, chroot'd
  exec-loop, a served-binary ticker) and named the classes: the mass
  generation bump's invalidation STORM was the systematic killer (dead
  tickers, getcwd ENOENT, exec SIGBUS); deleted-mmap fallback_blob was
  already correct. The fix = the Phase 5 spec's documented precise
  refinement: `swap_tree` split into swap_rebuild + policy —
  `rollback()`/`branch_select()` keep the conservative bump-all (dead
  guests); `rollback_with_delta` bumps exactly the delta's paths (the
  changed set the block arm's apply trusts byte-exactly) — PLUS the
  swap-orphan sweep: overlay-backed nodes whose paths leave the new tree
  were live FOREVER (mark_deleted rides guest unlinks only) — now swept
  deleted-and-draining (DAX-scratch excluded — the Phase 21 machinery
  owns those). Measured: fs-arm in-place digs ×3 = 26/26, 0 rc, ticker
  probes 18/18 (pre-fix 5/6 dead per dig), walls 35–48 ms (same class);
  block-arm regression clean. Recorded then: rewound-log NUL holes —
  CLOSED by Phase 39 the next day (shrink-window collapse + flush
  reconstruction; the same probe named a second, wholesale-resurrection
  class — the structural residual recorded there).
- **Phase 39 — stale-write shrink window; the rewound-log NUL hole closed** (2026-08-19, lean): the p40 spike (`scripts/spike/p40-stale-write-hole.sh` + `p40probe.c`, three ticker shapes) named the delivery mechanism — on a WRITEBACK_CACHE mount the guest flushes dirty pages WHOLE: per-tick writers invalidate the page at each open (no KEEP_CACHE), land the tick at the STALE cached i_size in a fresh page, flush `(offset 0, len = stale i_size)` — the hole lands INSIDE the payload, no past-end offset to collapse; a kept-open fd instead flushes its full STALE page, resurrecting all pre-rollback content over the rewound tree — rollback defeated, not holed (fpos witness; fs-arm-side unfixable without a notify channel — guest dirty pages are unreachable — the block arm's guest-side apply is the structural answer). Fix, two arms behind the per-node shrink window (`swap_rebuild` snapshots live regular-file sizes pre-rebuild; armed on every shrink): (a) past-end collapse; (b) stale-view flush reconstruction (lineage-checked prefix match, 64 KiB cap, idempotent; prefix-mismatch stays positional; inside-length writes stay positional). **The window closes ONLY on its backstop deadline (2× max(entry, attr) + 250 ms) — never on evidence:** the evidence-close design was REFUTED by the dig's tagged trace (a reply reaching the guest is not proof the guest applied it). Recorded ambiguity price: deliberate real zeros past the prefix of a just-shrunk file inside the window get stripped (Gate-5-envelope class, bounded, named). The read side is a transient NUL VIEW (the envelope, read side), never a daemon hole — the dig probe's byte scan CONVERGES past the attr window, only persistent NULs are failures. Measured: pre-fix demos ×2 (first NUL exactly at the rewound end); post-fix p40 3/3 PASS — seek AND bash byte-contiguous across two swaps, the fpos boundary pinned; unit cells ×7; fs-arm in-place digs ×3 26/26 with the convergence-checked scan; block-arm regression dig 26/26. gate9d rider: the d4_*_unset clean legs on kernel 7.0 (the guest's uffd-served first touch wins the populate race) aligned to the FINDING contract — recorded, not forced. (Full mechanism trace + WTRACE/WEVICT evidence: pre-condensation text in git history.)
- **Phase 40 — open-fd witness: the rollback verb NAMES the resurrection vectors** (2026-08-19, lean): the Phase 39 residual has no honest fs-arm-side FIX (no notify channel exists, writeback-off narrows without closing, guest drain is the block arm's shape, stale-write fencing needs the guest's dirty set — fs-arm-invisible), but the RISK SET is enumerable, so the silent defeat becomes a loud one. `rollback_with_delta` walks the post-swap handle table under the same control hold and returns `delta.open_rewound`: every file with a WRITABLE handle riding the swap (path, daemon fds, `rewound` flag); plain `rollback`/`branch_select` clear it. Two spike-caught miscalibrations: intersecting with the delta missed the fpos class ENTIRELY (its ticks are guest-dirty, never staged, so the file is not in the delta — exactly why it resurrects); asserting seek.log misread the guest's per-tick open/close pattern. Final shape: ALL writable handles, `rewound`-flagged. Measured: unit cells ×2; p40 spike PASS — both rollbacks name `/p40/fpos.log fds=[8] rewound=false`, correctly omit seek.log. The dig flow records `open_rewound_n` into verbs-detail.jsonl (26/26, n=0 — the CORRECT evidence for per-tick open/close tickers; the channel proven by the p40 non-empty case). The witness enumerates RISK; the guest's dirty content stays invisible; the block arm's guest-side apply remains the structural answer for stateful files (closed production-side there by Phases 42–44, §4ac).

## Decision Gates — Results

Every gate: budgets frozen pre-run, never retconned; 3 consecutive runs
+ 1 independent verification unless noted; miscalibrations stamped as-is.
Scripts in `scripts/`.

- **Gate 0 — spike. PASSED 2026-07-28.** Guest boots on stock nydusd over
  vhost-user-fs-pci; host-side mutation guest-visible in ~2 s.
- **Gate 1 — conformance. PASSED 2026-07-29.** Rust and C++ cores agree on
  root hashes across the `cas-digest` oracles; pack backend conforms
  (tree hashes storage-layout-independent).
- **Gate 2 — read path. PASSED 2026-07-29, 11/11.** RAFS base through the
  layer: 3,457-entry listing, hardlinks, symlinks, FIFO/unix types, loader
  exec, sha256 equality vs host originals, `user.*` xattr, mutation smoke.
- **Gate 3 — boot. PASSED 2026-07-29, 18/18.** Guest root *is* the layer
  (switch_root); all 10 pseudo-fs mounts land; boot-to-first-command
  1689–1799 ms.
- **Gate 4 — mutation + durability. PASSED 2026-07-29.** 7 rungs + checkpoint
  (metadata burst, executable replacement, 1,027-entry archive, build mix,
  sqlite 10k rows, 512 MiB large file, sparse-beyond-1 GiB EFBIG by design,
  random writes sha256-verified) + 6-row durability matrix per the
  three-tier contract (kill -9 under load → last checkpoint; fsync ≠
  checkpoint via orphan list; SIGTERM → checkpoint; SIGUSR1 boundary exact).
  Stamped: 512 MiB staged-write VmHWM 2.66 GB → fixed in Phase 8.5.
- **Gate 5 — live rollback. PASSED 2026-07-30, 12 checks.** API checkpoint ==
  SIGUSR1 root; zero MIXED observations past the envelope; staleness envelope
  ~1.01–1.03 s at 1.0 s timeouts (bound 3.0 s); rollback op 9–11 ms; final
  state atomic; apisock owner-only. Recorded narrowings: in the cache window
  open()+read can see new content behind old size (converges at expiry,
  never past the envelope); fd pinned across rollback fails clean EIO;
  mapped pages stay stale — claim stands as **rollback visible to new opens
  within the envelope; re-exec/remap required for running binaries and
  mapped files.** Zero-timeout cost: find+head runs ~2.2×.
- **Gate 6 — sandbox fork. PASSED 2026-07-30 (Track A), 8 checks.** N=4:
  capture 927–945 ms; fork latency (stop → last child verified) 1713–1748 ms;
  per-child resume-to-first-useful-work 304–371 ms vs ~1.7 s cold boot (~5×);
  memory↔filesystem consistency in all 5 instances; branch + child-failure
  isolation; physical bytes 3.7× below N independent sandboxes (child packs
  ≈ 1/38 of parent store). Snapshot = full 512 MiB RAM copy (recorded
  stock-QEMU limitation).
- **Gate 7 — performance. First run 6/7 — C1 FAILS (stamped); Phase 7.5
  re-run 7/7 PASS, budgets frozen.** C1 readdir 4.4–9.0× stock (budget 2×) →
  0.986–1.502× after the fast path; C2 sequential 1 MiB read ≈ stock; C3
  checkpoint 25–44 ms at ~11.6k entries under write load (budget 1 s); C4
  rollback 22–40 ms + envelope 20–35 ms (budget 50/1500 ms). Claims: E1
  fork latency flat at 10× rootfs; E2 ~942 KB forked vs 3.55 MB independent
  (~3.8×); E3 resume 276–312 ms vs cold boot 3198–3442 ms (~11–12×).
  virtiofsd readdir ≈ stock nydusd — transport not the differentiator.
- **Gate 8 — distribution + cross-host fork. PASSED 2026-07-31, 17/17.**
  Simulated hosts (docker network, loopback proxies): byte counts + hit
  rates topology-faithful; latencies loopback-stamped. B1 cross-peer origin
  bytes 0.41% of the 303 MB blob; B3 cross-host fork memory↔fs consistency,
  roots pairwise distinct post-divergence; B4 remote child packs 21.9–23.7 KB
  each; whole-tree hash oracle identical across arms. Failure matrix all
  pass: origin-down warm (boot from peer cache), origin-down cold (bounded
  ≤ 60 s), dfdaemon-down fallback, scheduler-down warm, torn bundle (clean
  refusal). Recorded consequence: cold pull fetches the blob from origin
  exactly once however few ranges the guest reads.
- **Gate 4 re-run (Phase 8.5 chunked writes). PASSED 2026-07-31, 11/11.** C1:
  original absolute VmHWM budget miscalibrated — ~512 MiB of VmHWM is the
  guest's own dirty pages via the shared vhost-user memfd (transport-inherent
  on ANY virtio-fs backend); corrected pre-frozen budget Anonymous delta
  ≤ 64 MiB — measured −4 KiB…+1.4 MiB (pre-change staging ≈ 2.1 GiB). C2:
  1 MiB novel modification of the committed 512 MiB file grew data.pack
  1,065,958 B (vs ~512 MiB whole-file rewrite pre-change). C3: 512 MiB
  dd+sync 1754–1864 ms — ~0.76× the whole-file path replaced. Conformance
  suites unmodified (logical-model-invariance proof).
- **Gate 9a — CAS memory snapshots. PASSED 2026-07-31, 12/12.** M1 split
  550 ms for the 178.7 MB stream; M2 first-capture growth 170.2 MB (94k zero
  records collapse to one chunk), second capture after ≤1 MiB dirtying grows
  10.2 MB (~17× below a second monolithic stream); M3 join 351 ms; 4/4
  children restored (164–197 ms to verified), marker sha256 identical in all
  5 instances.
- **Gate 9.5 — cross-host memory fetch. PASSED 2026-07-31, 12/12.** F2 cold:
  39,009 records / 163.1 MB in 1010 ms, 40 origin requests (4 MiB lazy
  pieces); F2 cross-peer: 2 origin requests, rest rode peer A's cache;
  F3 warm: 1,241 novel records / 7.27 MB ≤ 16 MiB; F4 stop→last-child-verify
  5320 ms ≤ 7000 (export joined the critical path). Findings: immutable
  artifacts (live-meta.log killed); scheduler IsBadParent straggler exclusion
  root-caused in vendored v2.5.1, fixed at the origin (nginx/sendfile).
- **Gate 9b — uffd runtime COW. PASSED 2026-08-01, 12/12.** B1
  spawn→injected-ready 510–513 ms; B2 cont→verified 113 ms; B3 light child
  served 9.4 MB of the ~170 MB image (on demand only), heavy child 113.2 MB
  with marker sha256 matching; B4 pc.ram Rss = touched sets, never the full
  512 MiB; B5 the heavy child's 32 MiB dirty left sibling and store
  untouched. N children = Σ(touched) against a 1× image.
- **Gate 9.7 — cross-host serve. PASSED 2026-08-01, 13/13.** Cold:
  spawn→ready 337 ms through the fabric; cont→verified 4,599 ms (vs 113 ms
  local — lazy-network cost); 22 origin requests. Warm: 1.0% of cold ≤ 2%
  budget, resume 216 ms. Cross-peer back-to-source — the MIN_PIECE_LENGTH
  finding. Failure arms: peer-proxy kill → bounded retry (250 ms/1 s/4 s)
  then loud serve death + stalled vCPU; content never fabricated.
- **Gate 9c — Firecracker Track A. PASSED 2026-08-02, 44 checks.** Guest
  root on the AgentVFS layer via the new in-tree vhost-user fs device. C1:
  5,486-entry listing matches the host oracle; boot-to-first-command medians
  1282–1294 ms (budget corrected pre-run and stamped: ~1.0 s is the stock
  distro kernel boot — VMM-independent; FC setup ~20 ms). C3 live control:
  envelope 1022–1036 ms; rollback 9–11 ms. C4 fork with DEVICE_STATE:
  capture 381–485 ms, parent survives, keeps working; 4/4 children
  resume-to-work 274–333 ms; memory↔fs consistency all 5 instances; bytes
  3.6× below independent. Failure arms: dead backend → clean HTTP 400, VMM
  alive; non-DEVICE_STATE backend → clean 400; backend kill -9 → guest I/O
  stalls, VMM API-responsive.
- **Gate 9d — FC memory CAS + runtime COW. PASSED 2026-08-02, 43/43.** D1
  512 MiB Full snapshot splits in 832–886 ms; mem.pack growth ~95.9 MB vs
  536.9 MB raw (zero-collapse + dedup). D3 lazy restore 157–176 ms — beats
  9c's eager 274–333 ms; ~16.8 MB served per child. D4 hazard arm
  (load-bearing): the unregistered-mapper hazard is real on both VMMs — FC
  device death / QEMU content corruption — both exact with the VMM-agnostic
  cooperative-registration block. D5 lazy fork parity: N=4, fork 3183–3224 ms
  (split + serve/daemon starts now in-window), per-child resume ≤254 ms; fs
  bytes 3.6×, mem ~94.4 MB one-time vs 4×536.9 MB raw. Failure arms: loud
  activation failure, stall-no-fabrication, corrupt manifests rejected
  loudly. (Later runs: `d4_qemu_unset_hazard_detected` miscalibration loud +
  flaky since 2026-08-08 — FIXED 2026-08-19: the clean-completion leg on 7.0
  (guest's uffd-served first touch wins the populate race) is the FINDING
  the arm's header contract always described — recorded, not forced; same
  for `d4_fc_unset_hazard_detected`'s clean leg (measured same day); 6.17
  expectations verbatim; no-registration/no-backend-stream negatives
  mandatory in every pass branch; r4 pin re-stamped across phases, now 444.)
- **Gate 9e — FC cross-host serve. PASSED 2026-08-02, 20/20.** `--firecracker
  --fetch` puts 9.7's fault-driven fetch on the second VMM, no serve-loop
  change. Cold: resume through the fabric 6,905–7,157 ms ≤ 15,000 (warm
  ~310 ms), fetching 27.5–28.4 MB of the ~127 MB artifact (~22%) across
  ~700 coalesced GETs; consistency + isolation on the remote child. Failure:
  proxy kill → 3 bounded retries then loud death + stalled guest; torn
  artifact → first fetch dies on checksum verification, zero adopted.
- **Gate 10 — speculative-chess on real VM fork. PASSED 2026-08-02, 67/67.**
  One deterministic workload, three mechanisms: regular-det 9.0 s wall;
  spec-det (cgroup) 9.7 s, candidate spinup 16.4 ms; spec-vmfork 40.6 s,
  per-window snapshot ~855 ms (256 MiB) plus ~3×(133 ms fork + daemon
  bring-up). Identical trajectories and hit rates (18/30) across modes — the
  cross-mode oracle held byte-for-byte. The win: winner child's reply costs
  ~0.05 s with the inherited ponder cache (18/18 hits) vs 0.5 s cold repay;
  vmfork cannot overlap speculation with the actor's think (snapshot needs a
  quiescent guest) — the number Phases 11/12 attack. Kill arms: orphans
  detected, zero leftovers.
- **Gate 11 — memsnap latency. PASSED 2026-08-04, 16/16 ×3 +verify +1
  confirming.** S1 exec:-streamed split: 14–15 ms work after
  migrate-completed (vs serialized 841–902 ms). S2 parallel hashing:
  byte-identical manifests at 1/2/4/8 threads, speedup 1.11–1.32× (frozen
  low — parse/append-bound, debug build). S3 mapped-ram: live arm
  GATE11_SKIP on host QEMU 8.2.2; synthetic conformance green. The dormant
  S3 arm's latent capture-boundary bug (captures at the post-GO2 shell — a
  restored child would never print VERIFY_OK) is **guarded mechanically
  2026-08-19**: mapped-ram detected ⇒ GATE11_SKIP mapped_ram_live + the
  synthetic suite, never the broken arm; QEMU_BIN safe at any value. Gate 12
  T1 supersedes S3 for the live claim. R1 fault readahead: identical
  results, 7.8–18× fewer fill ioctls, +16–19% overshoot (bound 150%). R2
  thint prefetch: hinted cold cross-host resume 37–59% faster (budget 25%),
  adopted bytes within 8.2%; hint recorded against another manifest exits 1
  loud, no QEMU spawned. Margin note: default `--readahead 32` raises 9b's
  light-child served bytes to 27.4 MB of its 32 MiB budget — passing,
  narrower.
- **Gate 12 — fork-window latency. PASSED 2026-08-05, 16/16 ×3 +verify
  +regression.** T1 mapped-ram live on vendored QEMU 11.0.91: capture
  1291–1394 ms vs legacy 1283–1406 ms (parity — capture guest-bound, not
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
  RESOLVED: two distinct defects, same stalled-pre-fs signature — (1) FC
  serve skipped the backend's EEXIST event without UFFDIO_WAKE, parking
  nydusd mid-SET_VRING_ADDR (fix: wake on the EEXIST skip; 60/60 post-fix);
  (2) FC fork's SET_VRING_ENABLE is fire-and-forget, a restore's artificial
  kick could be eaten (fix: activate() fences enables with a reply-bearing
  GET_PROTOCOL_FEATURES round trip; 30/30 + 50/50 under jitter).

## Failure Conditions — None Triggered

**Fatal** (central claim fails): no working sandbox fork; non-atomic fork no
quiescence protocol fixes; fork cost scaling with rootfs — **all refuted**
(Gates 6–12: atomic fork on two VMMs, cost flat in rootfs size).

**Serious** (claim narrows): realized once — Gate 7 C1 readdir overhead
4.4–9.0× vs the 2× budget (2026-07-30) — **closed the same day** by Phase 7.5,
budgets frozen (re-run 7/7 at 0.986–1.502×). Other recorded narrowings shaped
the landed design rather than failing it: Gate 5's visibility envelope (new
opens only; re-exec for mapped files), Gate 9d's unregistered-mapper hazard
(cooperative registration now required), Phase 6's full-private-RAM copies
(superseded by 9b/9d runtime COW).

## Non-Goals

- AgentENV integration (convergence possible, not required) — no
  re-implementation of AgentENV's block-level shape (occupied space;
  file-granularity is the claim).
- Multi-writer distributed filesystem semantics — distribution is git-shaped:
  immutable CAS objects replicate freely (fetch/cache/P2P); mutable branch
  state stays node-local, moves by explicit ref push/pull.
- A custom `virtio-agentvfs` driver — virtio-fs already carries arbitrary FUSE
  opcodes; control verbs ride the daemon API socket (vsock only if an in-guest
  agent becomes a requirement).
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
- **Recorded residual (Phase 39) — CLOSED production-side on the block arm (Phases 42–44, 2026-08-19/20):** fs-arm in-place rollback guest-state resurrection — a kept-open fd's (or mmap's) dirty pages re-flush wholesale from offset 0 over the rewound tree (WRITEBACK_CACHE negotiated; virtio-fs has no notify channel): unflushed pre-rollback content silently RETURNS; the rollback is defeated, not holed (the complementary rewound-log NUL-hole class closed in Phase 39; p40's fpos witness pins the boundary). Fs-arm-side unfixable — guest dirty pages are fs-arm-invisible; Phase 40 made it a WITNESS (`delta.open_rewound` names every writable handle riding the swap; the caller restarts the workload or picks the block arm). The block arm's structural answer: guest-side drain (spec `docs/superpowers/specs/2026-08-19-agentvfs-phase42-block-drain-design.md`) — stop-first quiesce (two-pass SIGSTOP sweep, all-T wait, dead-man watchdog) BEFORE the FIFREEZE, then replacement apply (mkstemp→metadata→rename per File op: kept-open fds and MAP_SHARED mmaps orphan onto a dead inode; nlink>1 falls back to in-place + `shared` count). p42 spike 3/3 `P42_VERDICT[fixed]` + 1/1 `P42_VERDICT[off]` PASS-DEMO (the pre-drain residual reproduces deterministically — the closure-honesty A/B); Phase 43 production wiring (`rbapply --drain`, driver stop-first sequencing, adapter gates A/B — `open_rewound==[]` + `viol=0 ∧ held=orphaned+closed` — default-ON on the block arm, `AGENTVFS_FC_RBDRAIN=0`/`asrbdrain=0` opt out; drain cost stop 1–3 ms + apply 6–19 ms; the p42 spike is the standing held≥2 evidence); Phase 44 gate24 re-baselined drain-ON — budgets re-frozen 650/900 after an honest fail (`C46_DRAIN_FAIL` — the tail harvest's sparse copy under in-gate I/O, a pre-existing swing, not a drain cost), stamped never retconned. p42 stands in the spike battery alongside p40/p41 (§4ac); zero `src/` diff. **The fs arm keeps the witness with its recorded advice.** Resolved earlier (2026-08-19, full text in git history): (1) gate4 row-5's unlogged-completed-checkpoint race — a check miscalibration, not a daemon bug; row 5 asserts the contract via `tree_extends`. (2) the p32 spike's vanishing ticker — an FC pause/resume guest-timekeeping over-sleep anomaly (zero fs involvement; the p41 isolation ladder went 29/29 CLEAN); mechanism open.
- **Recorded flake (2026-08-19)**: one unidentified `cargo test -p agentvfs`
  unit-test failure (fail-fast truncated the aggregate at 238; failing
  binary's output not preserved). 12 subsequent `--no-fail-fast` rounds green
  at 444/444 each; chase round 2 same day: 12 further rounds green at 446/446
  each (full logs `out/unit-flake-chase-2026-08-19/`) — 24 consecutive green
  rounds vs the one failure; more same-suite rounds unlikely to catch it
  (better odds: per-binary isolation, or looping the ~60 s 65-test
  integration binary under load). Protocol correction: `--no-fail-fast` is a
  cargo flag, must PRECEDE the `--` (`cargo test -p agentvfs
  --no-fail-fast`); the transcribed `-- --no-fail-fast` form is
  libtest-rejected before any test runs, so earlier rounds cannot have used
  it. Unreproduced; on recurrence: repeated rounds, full logs kept (a mid-edit
  tree contaminated one round with a compile error — never edit `src/` while
  suite rounds run).
- **Hygiene**: gate11's dormant S3 arm had a latent capture-boundary bug —
  guarded mechanically 2026-08-19 (mapped-ram detected ⇒ SKIP + synthetic,
  never the broken arm; QEMU_BIN safe at any value); Gate 12 T1 supersedes
  it. Fixture gotchas: the FC trajectory is baked into the image (new
  trajectories are new instances); `fc_fixture.sh` re-annotates when
  annotate.py or the frozen trajectory is newer than the baked steps.
  Recorded wart (2026-08-20): gate24's sandbox-cleanup glob (`c*/run/cfg.json`)
  was a no-op, missing the instance-directory level, so cell sandboxes
  (~23 GB each) accumulated until hand-swept — surfaced as ENOSPC mid-gate24
  during Phase 44 (~1.1 TB hand-swept); FIXED 2026-08-20: glob
  `c*/*/run/cfg.json` + rm -rf guard tightened to
  `dirname(realpath(sandbox)) == root` (only a DIRECT child of the sandbox
  root can be swept — never the root itself, deeper, or outside it) +
  per-sandbox sweep reporting; validated print-only against a real OUT (old
  glob matched 0, new 16/16) and on a synthetic tree (root itself,
  outside-the-root, two-levels-deep, invalid-JSON, non-`c*` all correctly NOT
  swept); gate25's cfg.json consumer is a different, already-correct guarded
  shape — gate24 was the only carrier.
- **Deferred / unfunded levers** (each priced; revisit only on product need):
  - Guest page-cache elision from the RAM image — **REFUTED on economics**
    (2026-08-17 census, `scripts/spike/page-cache-census.sh` +
    `src/agentvfs/examples/page_census.rs`): DAX took the durable marked
    share, dedup the repeats, lazy fetch the transfer; ~135 MiB elidable ⇒
    ≤ tens of ms saved once at capture vs ~250 ms per restore in serialized
    uffd refaults — net negative; would re-couple RAM-restore correctness to
    fs-checkpoint reachability. Scope: ≤4 GiB cli workloads; OSWorld-scale
    desktop guests unmeasured.
  - fs-path touched-set prefetch — refuted on paper (read serve is 0.5–0.6%
    of the pytest step on both arms; the op floor is first-touch-METADATA-
    bound, which data prefetch cannot touch).
  - uffd fill-thread pool — sized, not funded (serial handler: ~86 µs mean
    fill × ~6.5k faults/restore, largely overlapped with post-restore
    compute; a 2–4-thread pool caps at ≤0.5 s/restore on the ~270 MB re-touch
    shape; the ceiling scales with re-touched working set — revisit if
    large-memory restores become hot).
  - Compiled guest apply helper — measured out (Phase 34: the cost was the
    serial transport window, never the apply; kept, opt-out).
  - `trusted.overlay.redirect` reconstruction into CAS — priced, unfunded
    (Phase 27).
  - vhost-user-channel dirty query — recorded escape (Phase 23), unfunded.
  - Compact merged index (overlaybd production evidence ~16 B/record, <300 KB
    for >50 GB images) — spec input only; feeds roadmap L0.2's open fork
    (CAS-format spill vs separate on-disk structure).
  - Fork-replay squeeze (the §4az 3–9% child-replay overhead) — MEASURED OUT
    2026-08-28 (§4bd): hugepages neutral on the heavy fanout cells (f2 walls
    and per-child heavy-step durations identical; §4c concurs); prefetch
    already ships on the serve path; the "readahead 32→128" candidate has no
    in-tree referent.
  - Compound open+read+release opcode (p72 sizing, §4be) — LANDED 2026-08-29
    as p73 B1 (§4bf): vendor opcode + guest kernel patch, ops −19.5%, wall
    −8.5% median; default-on the same day (`AGENTVFS_COMPOUND_RO=0` opts
    out; the fs arm boots `vmlinuz-compound` by default). Walk fusion sized
    dead (≤3.9%).
  - FOPEN_NOFLUSH on RO opens — REFUTED as designed (§4be): inert under the
    negotiated WRITEBACK_CACHE; knob in-tree (`AGENTVFS_NOFLUSH_RO`), default
    off. Revives only with the no_writeback bundle below.
  - **WRITEBACK_CACHE divergence** (surfaced by the p72 A1 dig): the guest
    mount negotiates writeback cache — `VfsOptions::default()` carries it and
    `Vfs::init` discards the backend's init() exclusions — against the
    Phase-4 contract ("WRITEBACK_CACHE off"; vfs.rs's init exclusion never
    reaches the wire). The p39/p40 resurrection machinery compensates for
    exactly this. A `no_writeback` flip at the AgentVfs Vfs construction is
    priced (guest loses writable shared mmap; writes go writethrough;
    NOFLUSH unlocks; the resurrection class narrows at the source) —
    **pending owner decision**.

## External Technique Survey — overlaybd (2026-08-15)

containerd/overlaybd's sbimg doc surveyed against the measured record.
Transport-level wins NOT portable (Phase 19 priced the block arm directly);
stateless serving and no-copy-up writes already held at the fs layer
(single-file CAS offset records; Gate 8.5 chunked writes); merged O(1) index
refuted as a suspect (§4i); serve-side coroutine concurrency (PhotonLibOS)
refuted on the FUSE serve path (§4h — serve is 12.7% of wall post-17). Three
portable candidates: one funded (seekable compression → Phase 20, landed),
one refuted on paper (touched-set prefetch), one spec input only (compact
merged index → roadmap L0.2). Security rider: the doc's block-interface
attack-surface argument adds weight to the recorded threat-model hardening
gap.

## External Technique Survey — FUSE optimization frontier (2026-08-19)

Sources: cberner/fuser, zargony/fuse-rs (legacy — fuser forked from it),
Sherlock-Holo/fuse3 (async; exposes no_open/no_open_dir, readdirplus, async
direct IO), docs.kernel.org's FUSE doc (queue model, splice,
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

Mapped onto the two transports. Candidates, NONE funded — each needs a
census A/B against the §4f noise band before landing.

Guest path (vhost-user): io_uring/splice/passthrough do not apply — the
transport is already a shared-memory ring, DAX its bypass mechanism
(Phase 13). Op-elimination levers against the measured op mix (157k
ops/step, lookup 25% / flush 14%, §4i; first-touch-bound, §4l) — mechanism
verification LANDED 2026-08-19 (crate: vendored fuse-backend-rs 0.14.0,
`src/vendor/rust-vmm/fuse-backend-rs`; kernel: v6.17 fs/fuse/dir.c, shared
byte-identical by virtio-fs):

1. **Negative dentry caching — LANDED, default-on (owner call 2026-08-19; `AGENTVFS_NEG_ENTRY_CACHE=0` opts out).** Before: `lookup` replied bare `Err(ENOENT)` — uncacheable, so every re-lookup of a missing name re-issued FUSE_LOOKUP (the 2023 `negative_dentry_timeout` series never merged; the daemon reply shape is the only route). Fix: reply `Ok(Entry{inode:0, entry_timeout})` — the vendored crate passes nodeid 0 + entry_valid through untouched, the kernel caches the negative for entry_valid; coherence inherits the 1 s entry_timeout (the Gate-5 envelope covers a wrongly-cached negative); probe sites stay bare-ENOENT by design (a cached `.agentvfs-rbpack` negative would hide a freshly-served pack mid-rollback). Census prerequisite: ENOENT = **87.0% of exec-phase lookups** (pytest step 88.3% — import/namespace/.pyc repeat probing). Measured: exec-phase lookups **−58.7%** (68.9% of genuine misses stopped reaching the daemon), reproduced tight ×3 and confirmed at 7+7 (−59.3% median); the positive-lookup rise was n=1 noise. Wall read: pytest-step −6.5% at 7+7 — recorded as suggestive, unproven. The recorded gap (the frozen trajectory has no delete/move ops — probe-missing → rollback-creates) CLOSED by a dedicated in-place-rollback envelope spike (3/3 + off-arm control; ~229 window probes absorbed to 4; content verified inside the envelope). WR cell PASS; no-env reset regression PASS. Correction stamped: the rbpack probe sites are unit-test-only (a block-arm channel) — earlier phrasing claiming probe hits was wrong. (Per-dig evidence chain: pre-condensation text in git history.)

2. **no_open — REFUTED as a restricted shape; full shape is a redesign,
   NOT FUNDED.** The kernel's no_open is per-connection and all-or-nothing
   (error-driven: an ENOSYS to OPEN sets fc->no_open; no reads-only
   selectivity) — writable opens skip OPEN too, WRITE arrives fh=0,
   RELEASE never sent, and a fh=0 write path would need its own copy_up —
   without it `commit_content_hash` SILENTLY discards the write
   (vfs.rs:4602-4611, the rollback-wins contract); ATOMIC_O_TRUNC must
   also come off (O_TRUNC would be satisfied guest-side only). Wiring
   gates: nydusd's AgentVfs branch sets no_open=false (fusedev.rs —
   per-handle staged writes); the router merge whitelist passes only DAX
   bits.

3. **no_opendir-only — LANDED 2026-08-28, default-on (p72, §4be; the "revisit
   if opendir re-measures hot" trigger fired: p72 sized opendir at 5.7% of
   ops and 21% of daemon serve).** Built exactly to this shape: fh==0
   readdir/readdirplus branches over the per-node snapshot cache graduated
   to pin-at-install (unpin on bump/replace/evict, drain-evict mirroring
   close_handle). The knob gates negotiation at `create_vfs_backend` AFTER
   the hybrid-mode override (which stomps `no_opendir` — the first A/B
   measured engagement zero and the envprobe arc traced it). Measured 3+3:
   opendir/releasedir 4.3k→0; total ops −10.3% (readdirplus/readdir counts
   fall too — no per-entry transient ref churn); wall −3.1% suggestive;
   reset/fanout armed cells green.

4. Kernel readdir cache (FOPEN_CACHE_DIR) — expected to fall under the §4l
   first-touch refutation; cheap to confirm with the permanent census.
   (CACHE_SYMLINKS already negotiated — vfs.rs `init`.)

Host product path (/dev/fuse, C++ adapter): `fuse_adapter.cpp` runs the
high-level API with direct_io=1 and all attr/entry/negative timeouts
zeroed — maximal round trips by design (rollback coherence). Levers in
headroom order:

1. **io_uring server backend (6.14+)** — kills the per-op syscall half
   without touching semantics.
2. **Passthrough for base-file reads (6.9+)** — constrained by the chunked
   CAS layout (one backing file per FUSE file: whole-file objects or
   materialized blobs only).
3. **Metadata caching where the contract permits** — the zeroed timeouts
   are a coherence choice, not a law; branch-scoped or read-only sessions
   could negotiate nonzero timeouts safely.
4. Writeback cache — measured out (§4j: 3320 ops / 6 ms / 1.4 MB per step —
   nothing to aggregate); stays parked.

Verdict: daemon-side FUSE work is spent; the block arm stays the structural
answer on the guest side, and the kernel work above mostly validates that
choice rather than undercutting it.

## Memory-Snapshot Path — Optimization Backlog (all four landed 2026-08-08)

From the agent-state baselines warmup sweep (5 arms × 3 shapes,
`benchmarks/agent-state/baselines-config.md` §7b): with snapshot sizes
comparable to AgentENV-fc, the fs layer itself was never the cost (fs
commit 7–9 ms, fs rollback 21–26 ms). The four levers, in measured-headroom
order, all landed: (1) dirty-range-driven incremental split (Firecracker
`GET /vm/dirty-memory-ranges` — hash only dirtied pages → checkpoint time
and store O(dirty)); (2) memserve-based restore (uffd path serves pages
lazily from the CAS pack → restore O(working set), not O(image)); (3) drop
the raw mem file after split (memory was stored twice per checkpoint); (4)
warm-pool the FC+nydusd pair (landed FC-only: the daemon spawns at claim as
the store's sole RW owner — exactly the rollback's discard semantics; a
pre-spawned daemon on the live store would either recover-truncate the
active daemon's unfsynced appends or break the commit chain past one
restore).

## Arc — Capture and Block-Arm Improvements (p56–p63, decided 2026-08-21)

Owner direction, six points, one spec (`docs/superpowers/specs/2026-08-21-agentvfs-phase56-capture-arc-design.md`; one capture variable per gate run — the c46-saga house rule):

1. **Pre-fault port closing the p49 stale-inherit hole [landed 2026-08-21, p56]** — port `KVM_PRE_FAULT_MEMORY` from the kvcache-ai FC fork (`dcb1186c`, clone `/tmp/kvc-fc`) into `thirdparty/firecracker` (virtio-fs-device @ `a6d4e8f7`; adapt to v1.16.0-dev, not a cherry-pick); wire pause → census → pre-fault the pagemap-bit-62-scoped absent set (size gate: naive ~4 GiB full-absent pre-fault blows the pause window; pread measured 6.7–12× there) → re-walk split via the adapter's curl FC channel; the p49 oracle's new prefault arm must flip STALE-PROVEN to fresh-reads.
2. **Block-arm async harvest [landed 2026-08-21, p57]** — freeze-point sparse copy in-verb (9–52 ms); parse/apply/commit land post-verb while the guest runs (~155–295 ms/verb off the 1114 ms-class wall; the RAM half dominates, no fs-arm parity promised); CAPTURED→LANDED durability watermark replaces triple-durable-at-return; rollback walls land synchronously by design.
3. **Gate isolation + block-arm live re-baseline [landed 2026-08-21, p58 — flip NOT taken: the live-ON gate FAILED c46 on max (3854 vs 1100) under a certified window; the p53 opt-in STANDS on regression-class evidence, mechanism open]** — `sudo systemd-run --scope` (AllowedCPUs/IOWeight/IO caps on nvme0n1p1/MemoryHigh+Max, then `sudo -u zzh` inside; no user manager, password sudo); protocol freeze 900/1100 → isolated control gate (must converge toward the 216–283 ms dedicated tails, else STOP) → isolated p47 block A/B (≥2× must reproduce) → isolated gate24 block-live-ON ×2 → flip criteria (all-pass, new stamp with tripwire arithmetic, net-wall accounting, consumer sweep incl. gate25/p27, owner approval). Under clean isolation a c46 breach is regression evidence — the environment excuse expires.
   **p59 follow-up (landed 2026-08-21, mechanism CLOSED, mitigation opt-in):** the "~7× posture sensitivity" reading is refuted — under a held 2–4 GiB writeback backlog BOTH postures inflate into the same 1.1–2.9 s tail class (p59c: live rb-c1 346/2070/2879, stock 334/1980/1657; separating law over 18 legs: builder overlap ≥1.2 s or residual io.some ≥50 ⇒ inflated 7/7, exposure ≤0.5 s ⇒ flat 11/11). Posture shifts EXPOSURE PROBABILITY only (live's 1.9–2.2 s checkpoint cadence lands rb-c1 mid-build 5/5; stock's long checkpoint + in-pause dump sync_all usually pushes past the storm) — the p58 stock control's 551 was a phase-luck draw. Storm source: the per-commit async image builder (2.6–3.2 GiB staging + mke2fs per commit, duty 29–32% of gate wall; rollbacks kick builds too). Mitigation: `AGENTVFS_FC_CAPTURE_DIR` relocates harvest copy + parse scratch off-device (p59d knob-ON: parse 108–172 / copy 16–77 ms every leg vs p59c's 484–1991 / 290–1355 inflated); the on-device land copy-back residual (0.6–1.9 s under storm) is the open p60 candidate (async copy-back = state-triple durability contract change = spec territory; builder-side storm reduction trades fork-readiness = owner call). Full record: baselines-config §4al; gate24 STAMPED #5.
   **p59-v2 (2026-08-22, the armed v2 cell — FAILED twice, flip stays vetoed):** gate24 live-ON + capture_dir armed FAILED c46 on both budgets, both runs (walls [3180,1758,874] med 1758; [3102,1527,2765] med 2765). The knob worked as built (copy 17–32 / parse 103–172 ms flat, all 6 legs) — every inflated tail is now the on-device land copy-back residual (85–94%), under an in-gate storm harsher than p59d's injection (Dirty peaks 5.7–6.2 GiB, builder walls 12.5–21.9 s). Exposure law held 6/6. Blocking item = the p60 spec (§4am; gate24 STAMPED #6).
   **p61 resolution (2026-08-22 — the flip's gate leg is GREEN):** p60a/p60b measured out (pacing stretched the storm +46%; debounce's sizing premise was false — the real ck→rb gap is 3.8–6.3 s); the winning lever is `AGENTVFS_FC_LAZY_BUILD` (opt-in) — the speculative per-commit builder kick suppressed, killing the storm at the source with zero contract change. Armed gate v3 (live + capture_dir + lazy) PASSED c46 in both runs ([652,435,455] med 455; [629,505,534] med 534), rollbacks flat inside the v1/v2 inflation regime (Dirty 1.2–1.5 GiB, io.some 13–21), net wall 1010/1048 s = fastest live-ON ever recorded. Priced trade: one synchronous ensure_image build per dig prepare (6.8–15.6 s) + a fork to an unbuilt root pays a full sync build; c5 walls unmoved. p60c (async copy-back) shelved unless eager fork-readiness must coexist with live. Consumer sweep GREEN 2026-08-22 (§4aq): gate25 armed PASS (cold sync mint 6158 ms intact under lazy; manifests 626==626) + p27 armed PASS (RDPROBE_OK; regression cell green; zero `built` lines in either log). Only remaining flip leg: owner approval (§4an–§4aq; gate24 STAMPED #7).
   **p62 flip LANDED (2026-08-23, owner-approved option A):** live + lazy_build + capture_dir=/dev/shm/agentvfs-capture are the block-arm DEFAULTS (adapter-side; daemon serde defaults untouched), plus the p62 capacity guard (capture fs unusable or < 2× upper ⇒ loud on-device fallback, never a mount failure). Zero-env certification ×2 PASS (c46 med 453/387, max 468/492, net 914/939 s — the fastest configuration ever through gate24). The p53/p58 veto is CLOSED on evidence (§4ar; gate24 STAMPED #8, tripwire frozen pre-run: med >900 or max >1100 breach, any wall >800 early warning).
   **p63 (2026-08-23 — the flip's last loose end CLOSED, the hazard falsified):** the residual-drain dig (10 digs on the flipped default) measured a foreign Dirty mass-expire ≤4.5 GiB across the verb ⇒ FLAT (three clean overlaps, 277–347 ms, inside the HOLD band); the p61 1008 ms excursion re-attributes to the stamped bursty host-stall class (caught unaided in drain-4: 691 ms, land-residual-owned, io.some 0.6, no drain). The exposure law keeps its two arms; the third candidate is a NON-arm. The 1 Hz sampler folded into the gate24 driver (GATE24_SAMPLER=0 opts out), dogfooded zero-env: PASS, c46 med 424 (§4as).
4. **PARKED, design input only**: AgentENV-style shared read-only base image + per-child CoW overlay for fork fanout — their ublk refcounted template sharing is the one axis their design beats ours; our store economics (1–16 MB/fork) already beat their 0–581 MB dedup-thermal.
5. **FUSE reducers** (io_uring backend / passthrough base reads / branch-scoped metadata caching) **stay unfunded** — re-evaluate only if the fs arm remains default after p57.
6. **Comparison-record note**: AgentENV ≥ v0.1.3 is stale-safe by default via KVM dirty tracking — every recorded agentenv-fc number (§3b, the 7.41 s frame) describes pin 07933a6 + mincore; a future re-baseline measures a different baseline on both axes (correctness fixed, tracking tax added).

Audit provenance: kvcache-ai/firecracker fork verified at `dcb1186c` (clone `/tmp/kvc-fc`; endpoint follows the tracking knob, vm.rs:329-340); aenv-deps release = `90288c39`, predating the pre-fault API.

## Arc — Checkpoint-Latency Contract and Store Scaling (p64–p71, 2026-08-25 → 2026-08-28)

Owner direction: close the agent-state matrix's remaining checkpoint-latency rows (the post-v15 question "why is every verb row slower than agentenv"). Lean phases; the design record is here and in baselines-config §4at–§4bd; gate evidence v16–v26 (§3b–§3e).

1. **p64 — the dirty-page contract** (landed 2026-08-25; default-ON fs arm 2026-08-26, `AGENTVFS_FC_TRACK=0` opts out; the block arm stays fenced): zero-copy live split (hash in place from the MAP_SHARED guest_mem, dedup hits pre-classified) + the vendored FC's `GET /vm/guest-dirty-log` (fetch-and-clear KVM bitmap **∪ the vhost-user-fs backend's LOG_SHMFD** — the union is what makes the contract restore-sound: backend-DMA pages the KVM log alone misses) as the Diff present-set; virtio-blk escapes both logs, hence the block-arm fence. Steady-state epochs 11–56k dirty vs 1M present pages → live_hash −77…−85% on the contract arm.
2. **p65–p68 — the index stack** (2026-08-26): the cumulative-store taxes died in sequence — snap cadence (persist only past a 16 MiB meta.log lag, p65); `mem.idx`, the git-pack-.idx two-tier table (mmap'd sorted base + small delta, delta-first lookup, merge on cadence, p66); the size-proportional lag `max(4 MiB, table/16)` (p67); `data.idx` (the same table for the FS half) + heads-only `index.snap` v2 (48.8 MB → ~1 KB per write_ref at the 29 GB store, p68). Read-only open 3.4 s → 10–15 ms at the v16 store's 1.02M-entry FS index; subset gates v17–v20 16/16 each.
3. **p69 — meta.log compaction** (2026-08-27): `memsnap compact-meta` drops the both-tables-covered prefix (C = min(mem.idx.b_len, data.idx.b_len); Head envelopes are covered by no table and carried live), rebases both tables + the heads snap onto the shortened file via `write_pack_idx`, version gate 6–9 fail-closed for pre-p69 binaries, the meta.log rename lands LAST (every crash window degrades to a cold scan of the still-complete old log). 387.1 MiB → 4.4 KiB in 0.4 s at the v21 store; gate-fresh 86.4 → 1.7 MiB in 2.2 s.
4. **p70 — the mem-side append epoch** (2026-08-27): `MemStore::begin_append_epoch` — std flock on `mem-append.lock` + resync (consistent-prefix extension + envelope harvest past a new `meta_pos`) closes the serve-leg concurrent-append stale-cursor class (the sibling's record lost via the uncovered merge; the stale-cursor hash serving a silent truncation — both drilled as negative controls). `write_thint` takes it around write+commit; the split path keeps single-writer discipline by design.
5. **p71 — the mem-side async land** (2026-08-28, default-ON fs arm, `AGENTVFS_FC_ASYNC_LAND=0` opts out): `memsnap split --live --defer-land` splits the live Diff into capture (in-pause: present-set + hash + dedup + miss copies into a pre-reserved arena, ZERO store mutation, guest mappings dropped, `captured <mhash>` — the mhash is final at capture) and land (post-resume, on a `land` line or stdin EOF: the p70 epoch + the dedup-checked replay + mtail/manifest writes + commit — the fsyncs and any due p67 merge off the verb). The lineage promotes `ckpt_manifest`/`mem_base` only at LANDED; rollback/fork/next-checkpoint boundaries force-land; a failed land is recorded and chains past (torn-tail-safe); adapter death lands via EOF. Gate v26 16/16 (40/40 watermarks landed): reset ck 725→190 / 450→285 ms — **below agentenv's 198/367** — linear ck 0.52–0.53× agentenv, fanout ck pytest 619 < agentenv 711; the two-instance head-to-head flips to 5/6 checkpoint rows for agentvfs. The spike's honest arc: mechanism green → standalone all-miss c1 regression (per-record allocs over ~3 GB) → contiguous arena → pre-reserve (estimate = dirty/present pages × 4104 B); bounded +10–22% on the pathological standalone c1 only, no gate-scale c1 regression. Residual closures in the same arc: pid-tagged merge tmps (the open-vs-in-flight-merge race — a live sibling's tmp survives the sweep), full-compact mem.idx rebase (the shared `write_pack_idx` leg; the post-compact open no longer rescans), the §4az fork-replay squeeze measured out (hugepages neutral, §4bd).
6. **The matrix record** (§3c–§3e): the cumulative-store protocol (one shared store per arm per run; per-verb + instance-end `du` trails). v15 — the first full 8-instance baseline; v21 — the p64–p68 re-baseline (40/40 agentvfs-fc cells improved over v16, checkpoints −41…−79%); v24 — the SWE-bench re-test (4 instances, everything release, network-off: even 10/10); v25 — the full-matrix re-baseline (112/112; head-to-head 17/40 agentvfs — 6/8 linear ck, 8/8 rollbacks, 3/8 forks; the storage marginal law 3.0× holds across v15/v24/v25); v26 — the p71 validation above; v27 — the p71–p73 re-baseline (§3f: 64/64 PASS, head-to-head 17/40 → 21/40 vs carried agentenv-v25); v28 — the p74–p79 full-matrix re-baseline with a FRESH agentenv column (§3g: 112/112 PASS; head-to-head **24/40** — first linear-ck sweep 8/8, rollbacks 8/8, forks 4/8; agentenv v25→v28 reproduces at 1.007 median; the run also caught the p79 no_writeback regression — §4bq — and two stamped environment failures that forced the AgentENV home off the root LV). Release everywhere: AgentENV v0.1.3 (KVM dirty tracking default-on — the v15-era arm was its older pin + mincore; v24+ re-measures it), agentvfs at the phase tip, FC `053de296e`.

## Arc — fs-arm request-path levers (p72–p78, 2026-08-28/29)

Owner direction: optimize the fs-arm request path itself, block arm off the table. One lean phase; the full record is baselines-config §4be. Census-detail sizing first (new `AGENTVFS_CENSUS_DETAIL` stream: per-release chain records + lookup path-depth histogram): flush.ro 5.2%, opendir pairs 5.7% (opendir = 21% of daemon serve), walk fusion ≤3.9% (dead — negative dentries gutted it), small-RO-chain compound fusion ~14.4% (the one big lever; priced at a guest kernel patch; unfunded). A1 (FOPEN_NOFLUSH on RO opens) REFUTED as designed: engagement zero; the measured arc (daemon gauges → wire tee → libfuse control) rooted it at the kernel honoring NOFLUSH only without writeback cache, while the fs arm negotiates WRITEBACK_CACHE via `VfsOptions::default()` — `Vfs::init` discards the backend's init() exclusions, so the Phase-4 "WRITEBACK_CACHE off" contract never reached the wire (the p39/p40 resurrection machinery compensates for exactly this divergence; a no_writeback flip is a separate pending owner decision — priced: guest loses writable shared mmap, writes go writethrough, NOFLUSH unlocks). A2 (no_opendir) LANDED default-on: fh==0 readdir/readdirplus over the snapshot cache graduated to pin-at-install; knob at `create_vfs_backend` after the hybrid-mode override (the first A/B's zero-engagement caught the override stomping it); 3+3 A/B −10.3% ops, opendir serve eliminated, wall −3.1% suggestive, all shapes green incl. zero-env certification. p73 (2026-08-29, §4bf) took the two priced levers. B1 — the compound read-only open — LANDED behind `AGENTVFS_COMPOUND_RO` (default off) + the `vmlinuz-compound` guest kernel (`kernel-dax/fuse-compound-ro.patch`, stacked on the dax patch): one round trip replaces an RO small-file open+reads+flush+release chain, the reply filling guest page-cache folios under an fh-0 handle (no FLUSH/RELEASE; exact-fill-or-decline on both ends; scratch/deleted/non-regular/oversized decline to the stock open; fh-0 read/flush/fsync defensive tails daemon-side, lseek local-fallback guest-side). The debug arc is the record's heart: engagement-zero with both-way negotiation rooted at the crate's explicit-delegation `FileSystem for Arc<FS>` blanket impl missing the new method (trait-default ENOSYS); then guest-side discard of every serve (`fuse_simple_request` + out_argvar returns the payload length, not 0); then a boot wedge on the first multi-folio compound (`filemap_add_folio` returns the folio locked — the read-side fill→mark→unlock contract). 3+3 + 2-control A/B: 7,104–7,236 compound/cell (≈ the sized 7,014 chains), declines 0, ops −19.5%, wall −8.5% median (bar met), controls zero-engagement both directions, 8/8 oracles. C — vring adaptive polling (`AGENTVFS_VRING_POLL_US`, default 0): a spin phase at the end of process_kick; serve −23%, wall −5.6% median, opt-in. §4bj (2026-08-29) priced the host cost from the gauges (~0.2 core while fs-dense, zero when quiet — the 250 µs budget expires with the guest), re-confirmed post-compound (serve −31.8%, wall −7.6%, op parity, 6/6 oracles), and flipped it **default-on** (`=0` opts out; zero-env cert + opt-out cell both proven).

p74 (2026-08-29, §4bh) re-ran the census on the flipped defaults: 108.9–110.2k ops/cell (−27% vs the pre-A2/B1 dig, matching the A/B's 109.4k median), compound declines 0. The count profile is now led by **revalidation** — lookup 17.9k + getattr 14.0k = 29% of ops at only 5.4% of serve (a round-trip-count class: the lever is guest-side cache policy under the §4l TTL cell, the staleness-envelope trade against p39/p40 flagged; 62% of lookups are ENOENT import probes, the unique-vs-repeat split unsized without a name-recording instrument) — and by **flush.rw 14.9k (13.6%**, the guest dup/close shape), which reprices the pending no_writeback decision from the p72-framed 5.2% RO slice to the full 14.4% flush class (NOFLUSH-on-RW needs it; the recorded costs stand). The serve profile is different work: fsync 52–56% of all serve (the Phase-4 durability contract) + fh0 readdirplus miss-rebuilds 22–24% (1,205 × ~1 ms — the A2 fh0 path's priced cost, 36% miss rate). The 128 KiB compound threshold validated (residual scope 1.0%); the walk-fusion bound re-measured 21% as an A2 instrumentation-visibility artifact (fewer readdirplus interns → deeper visible histograms), not actionable. The +~900 lookup rise vs p72 is A2's, not compound's (the p73 off-arm already sat at the new level).

p75 (2026-08-29, §4bi) sized the revalidation class the p74 census had crowned: per-exit `lk`/`ga` repetition lines (name hashes, never paths) + TTL-absorption simulation. Verdict: mostly REFUTED. The negative-TTL lever is first-probe-bound (8,254 unique of 11.1k misses; ceiling 2.6% of ops); the positive entry-TTL lever tops out ~5% and is partially honored already; and the getattr 12.8% turned out to be **invalidation-driven, not TTL-bound** — repeats arrive at median 2 ms (97–100% sub-1 s) through a working 1 s TTL, root-caused to the 6.17 kernel's `inval_mask ∖ cache_mask → sync` rule, dir-attr invalidation on every child mutation, and the setattr reply path zeroing the attr timeout on attr_version races. The remaining count levers are now: the no_writeback bundle (14.4% flush class, owner decision pending), invalidation-reduction (guest patch, semantics trade, unfunded), and the serve-side classes (fsync 52–56%, fh0 readdirplus 22–24%).

p76 (2026-08-29, §4bk) priced the no_writeback bundle end-to-end (`AGENTVFS_NO_WRITEBACK`): WRITEBACK_CACHE off the wire (the Phase-4 contract restored) + FOPEN_NOFLUSH on every open/create, the staged drain moving FLUSH→RELEASE. The A/B beat the sizing: wire flushes → zero, ops −20.8% (getattr −4.5k and setattr −4.4k follow the writeback invalidation storms; write +64% count at half the bytes — writethrough), serve −14.6%, wall −4.5% median, oracles 6/6. Costs recorded: no writable shared mmap (no consumer in the dig — CORRECTED at §4bo: still works on 6.17 via the iomap writepages path; only the batching semantics change), no close-time error reporting, the p39/p40 writeback-divergence compensation goes dormant. The §4bo sweep measured zero blast radius, and the owner flipped it **default-on** (§4bp, `=0` opts out): stacked on the final posture it still holds (−20.5% ops, wall −3.9% median, zero-env cert green).

p77 (2026-08-29, §4bl) closed the getattr class without landing anything. The p75b mode split: the storm is half dir, half file. The attrcache-keep kernel patch (atime into the cache mask + `fuse_dir_changed` no longer invalidating dir attrs) won engagement (getattr −50%, ops −5.7%) but REGRESSED wall +5.8% median — guest-side, in the import step, consistent with the workload's own cache-validation reacting to stale dir mtimes. The atime-only bisect proved the dir hunk carries both the win and the cost: atime alone is wall-neutral but buys only −5% of the class (the file storm is BLOCKS/setattr-race/TTL/expiry-driven, not atime). Verdict: the getattr class resists — nothing lands, vmlinuz-compound stays the fs-arm default, the variant kernels remain spike artifacts.

p78 (2026-08-29, §4bm) closed the arc's serve side: the two §4bi serve classes turned out to be ALREADY-PRICED Phase-17 knobs, re-measured on the post-p76 profile — `AGENTVFS_DEFER_FSYNC_MS=50` takes fsync serve 2.9–3.9 s → 3 ms (the durability-window trade is the owner's flip call) and `AGENTVFS_ATTRS_MEMO=1` carries the p72 fh0 rebuild path it predates (probe_attrs −71%, readdirplus serve −36%, semantics-free); stacked: serve −40…−57%, wall −8.7% median, oracles 6/6. Both knobs flipped **default-on** the same day (§4bn; `=0` opts each out; zero-env cert + both opt-out cells green, per-knob wall attribution memo ≈ −1.5 s / defer ≈ −2.4 s). The two-posture consumer sweep (§4bo) then certified the flips (posture A: reset+fanout, gate25, p27, gate24 6/6 all PASS) and measured no_writeback's blast radius (posture B: ALL PASS with wire flushes → 0 in every daemon lifetime — the residual flush count == the fsync count exactly, i.e. fsync's internal drain call). The request-path arc ends here: count levers exhausted (compound landed, TTL/attrcache refuted or closed, no_writeback landed default-on after the sweep), serve levers flipped on. The fs-arm default posture: no_opendir + compound_ro (vmlinuz-compound) + vring-poll 250 µs + attrs memo + deferred Tier-2 50 ms + no_writeback.

## Expected Progression

All phases complete through p78 (2026-08-29). The per-phase ledger lives in the Research Sequence, the arc sections, the Decision Gates, and baselines-config.md §3–§5; git history holds the pre-condensation ledgers.


## References

Verified in-tree (pinned trees as of each phase): QEMU `hw/virtio/vhost-user-fs.c`, `hw/virtio/vhost-user.c` (`thirdparty/qemu`); nydus `src/bin/nydusd/virtiofs.rs`, `rafs/src/fs.rs`, `rafs/src/metadata/mod.rs`, `service/src/fs_service.rs`, `service/src/block_device.rs`, `service/src/block_uffd.rs`, `service/src/fs_cache.rs` (`thirdparty/nydus`, reference only — build input is `src/vendor/nydus/`); pinned crates from `thirdparty/nydus/Cargo.lock` (`vhost 0.15.0`, `vhost-user-backend 0.21.0`); Kata `virtcontainers/nydusd.go`, `qemu.go`; AgentENV `src/sandbox/backend.rs`, `src/sandbox/firecracker/sandbox.rs`; Firecracker `src/vmm/src/devices/virtio/vhost_user.rs`; AgentVFS C++ `src/cas/platform/linux/fuse_adapter.cpp`, `src/cas/working_tree.h`, `src/cas/object_store.h`; roadmap `docs/roadmap.md`; per-phase specs `docs/superpowers/specs/`; design document `docs/design/agent-state-as-a-file.md`.

External: [virtio-fs specification](https://github.com/oasis-tcs/virtio-spec/blob/master/device-types/fs/description.tex), [Linux virtio-fs documentation](https://www.kernel.org/doc/html/latest/filesystems/virtiofs.html), [fuse-backend-rs](https://github.com/cloud-hypervisor/fuse-backend-rs).
