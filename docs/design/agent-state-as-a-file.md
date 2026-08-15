# Agent State as a File: The Design and Implementation of AgentVFS

- Status: design document for the `explore` branch (as of `26fe7c3`)
- Scope: the Rust AgentVFS — the writable, branchable layer over RAFS, with CAS-shaped runtime-state snapshots, sandbox fork, cross-host serve, and speculative fork
- Companion documents: `docs/explore.md` (research sequence and decision gates), `docs/superpowers/specs/` (per-phase design specs)

## Abstract

AgentVFS is a state layer for agent sandboxes built on one observation: an agent's entire state — its file state and its runtime state — can be represented as content-addressed records in a single append-only store. Once state is data, every infrastructure operation becomes a data operation: checkpoint is a serialization, branch and fork are O(1) ref appends, rollback is a ref move, migration is a ranged fetch of missing records, resume is demand paging. AgentVFS realizes this model as the writable layer over an immutable RAFS base inside the Nydus virtio-fs daemon, with QEMU and Firecracker as unmodified guests. A running sandbox forks into N children that share the parent's file state and runtime state by reference and diverge copy-on-write; children resume to first useful work in far less time than a cold boot, and physical bytes stay far below N independent sandboxes.

## 1. Introduction

Agents explore, and exploration goes wrong: a coding agent edits the wrong file, an ML agent poisons a training run, a speculative agent pursues a branch the verifier rejects. The answer is always the same — capture the agent's state so execution can be checkpointed, rolled back, branched, forked, or migrated — but state does not live in one place. File state sits in rootfs images, overlays, and block devices; runtime state — guest RAM, device state, and the filesystem's own live view — sits in VMM snapshot formats. Each substrate has its own tooling, identity scheme, and dedup story, and none compose: copying a sandbox means copying an image, forking means paying N times for N children, moving means shipping a monolithic bundle.

AgentVFS removes the distinction between state and data by making agent state a file: a set of content-addressed records in one append-only store per sandbox — file state as a graph of blake3-hashed objects, runtime state as 4 KiB RAM chunk records plus a manifest and one verbatim device record. Content addressing provides dedup, integrity verification, and fetchability by construction, and yields three capabilities that do not coexist in existing systems:

1. **File-granular version control of live file state** — checkpoint, rollback, and branch are metadata operations visible to a running guest within a bounded staleness envelope.
2. **Sandbox fork with shared file state and shared runtime state** — children resume from the parent's exact runtime image and share its file state by reference, diverging copy-on-write in both halves.
3. **Cross-host migration of live state** — a remote child fetches only the records it lacks, eagerly or on its first page faults.

## 2. Design principles

**P1 — Content identity.** An object's name is its content (`hash = blake3(tag ‖ body)`); a write whose hash already exists stores nothing, so dedup is a property of the write path.

**P2 — State as append-only records.** Mutable-looking operations — checkpoint, rollback, branch, fork — are record appends; a branch ref is the latest Head record. Nothing is overwritten in place, so frozen views stay valid forever and a parent store is shareable read-only with any number of children.

**P3 — Data before metadata.** Data file fsyncs before metadata file, never reversed; recovery truncates both to the last consistent prefix, so after any crash the state is some prefix of history: absent, never partial.

**P4 — One instant for runtime state and file state.** A snapshot must name a single instant of both halves; a child resuming runtime state from *t* and file state from *t′* describes a machine that never existed. The capture protocol makes the pairing structural.

**P5 — Never fabricate content.** Every record is verified — frame, checksum, re-hash — before adoption; if content is unavailable, the serving process dies loud and the guest stalls.

**P6 — Stock components.** The guest kernel, the VMMs, and the image formats are unmodified; AgentVFS converts stock artifacts (RAFS images, QEMU migration streams, Firecracker mem files) into CAS form and regenerates stock-consumable artifacts on restore. The one exception — a virtio-fs frontend device for Firecracker — is host-side only.

## 3. Architecture

AgentVFS is a backend inside the vendored Nydus daemon (`nydusd`), selected by an `"agentvfs"` key in the mount configuration: Nydus owns the immutable cold data and the virtio transport, AgentVFS everything mutable.

```text
   guest — stock kernel, unmodified
   applications · virtio-fs mount · page/dentry caches · guest RAM
        │ ① virtio-fs (FUSE messages)           ▲ ③ responses
        ▼                                       │
   nydusd — AgentVfs backend (fuse_backend_rs::FileSystem)
   resolve every path: WorkingTree delta → WorkingTree base → RafsSuper
        │ ② first write to a base file: copy-up into the CAS
        ▼
   ObjectStore — data.pack · meta.log · mem.pack
        │ ④ cold read miss on a base file: lazy stream
        ▼
   BlobDevice — RAFS blob (immutable base, optionally via Dragonfly P2P)

   ⑤ control plane (daemon API socket): checkpoint · rollback ·
      branch/create · branch/select · status — the backend appends
      Head records to meta.log (+ SIGUSR1 / SIGTERM hooks)

   memsnap — host-side tool
   ⑥ split:  VMM snapshot ⇄ CAS records (chunks · mtail · mman)
      join:   CAS records ⇄ byte-valid snapshot
      serve:  CAS pages ⇄ restoring child's RAM (userfaultfd)
```

*Figure 1: AgentVFS as the writable backend inside nydusd, with the numbered I/O paths: ① the guest's virtio-fs requests; ② copy-up of a first write into the CAS; ③ responses return over the same edge; ④ cold reads stream lazily through `BlobDevice`; ⑤ control verbs append Head records to `meta.log`; ⑥ `memsnap` converts VMM snapshots to and from CAS form and serves memory pages on demand.*

The **`AgentVfs` backend** (`src/agentvfs/src/vfs.rs`) implements `fuse_backend_rs`'s `FileSystem`, resolving paths through the `WorkingTree` delta (a tombstone means `ENOENT`) → base → `RafsSuper`, with lazy base reads via `BlobDevice` and copy-up on first write; its inode table owns nodeids, generations, and FORGET refcounting (the generation counter is runtime state — hash-including it would break dedup). The **pack store** (`object_store.rs`, `pack_store.rs`) holds `data.pack` + `meta.log` + `mem.pack` per sandbox (§4.1). The **RAFS base** is an immutable Nydus image (bootstrap + blob), lazy and optionally Dragonfly P2P. The **control plane** is five HTTP verbs on the daemon's API socket (`checkpoint`, `rollback`, `branch/create`, `branch/select`, `status`) plus `SIGUSR1`/shutdown hooks and an optional auto-checkpoint interval. **`memsnap`** (`bin/memsnap.rs`) converts VMM snapshots to and from CAS (`split`/`join`), packages them for transport (`export`/`fetch`), and demand-pages memory into restoring children (`serve`). One daemon per sandbox, with a Rust parse path over guest-controlled FUSE messages and a fuzz target for the deserializers, defines the security boundary.

## 4. The file-state half: one store, O(1) refs

### 4.1 Object model and pack layout

The store holds tagged, self-framing records (Figure 2): `blob` (file content), `tree` (a directory: sorted name, mode, kind, uid/gid, hash entries), `attrs` (xattrs, device numbers, hardlink group ids), and — for files larger than 1 MiB — 1 MiB `chunk` records plus a `bman` manifest, keyed by the *whole-file* hash so the logical object model stays whole-file.

```text
   ┌────────────────────────┐      ┌────────────────────────┐
   │  data.pack (payloads)  │      │  meta.log (index+refs) │
   │  frame│blob│body       │      │  hash → (offset, len)  │
   │  frame│tree│body       │      │  HEAD main → root@t₁   │
   │  frame│attrs│body      │      │  HEAD main → root@t₂   │
   │  frame│chunk│1 MiB …   │      │  HEAD child → root@t₂  │
   └────────────────────────┘      └────────────────────────┘
   ┌────────────────────────┐      ┌────────────────────────┐
   │  mem.pack (RAM)        │      │  operations — each one │
   │  frame│chunk│4 KiB     │      │  durable append:       │
   │  frame│chunk│4 KiB     │      │  checkpoint: ① then ②  │
   │  frame│mtail│dev tail  │      │  rollback: ② only      │
   │  zero → shared record  │      │  branch / fork: ② only │
   └────────────────────────┘      └────────────────────────┘
   ① payloads fsync first (P3)     ② HEAD append — O(1) in store size
```

*Figure 2: The pack store. `data.pack` holds append-only object payloads; `meta.log` holds the hash→offset index and the Head records that define branch refs; `mem.pack` holds RAM chunk records, indexed by IndexMem envelopes in the shared `meta.log`. ① payloads are fsync'd before ② the HEAD append (P3). A branch is its latest Head record, so checkpoint, rollback, branch, and fork are O(1) durable appends.*

Records are length-prefixed and checksummed, with an in-memory hash → (offset, length) index — the shape RAFS (blob + bootstrap) and git packfiles use. That is what makes refs cheap: commit appends payloads, fsyncs, then appends one Head and fsyncs; rollback appends a Head naming an older tree; fork appends a Head naming the same tree under a new branch — all O(1) and durable on return. GC is offline mark-and-copy compaction, swapping in a fresh file pair of live objects.

### 4.2 The durability contract

- **Tier 1 — Visible.** A write is appended to the pack and upserted into the working tree. Volatile.
- **Tier 2 — Durable bytes.** A guest `fsync` (or `O_SYNC` write) fsyncs the pack files; the bytes survive a daemon crash but appear in no tree. As in git, `fsync` orders bytes; only a checkpoint makes the filesystem durable. *(2026-08-15, Phase 17-F2 opt-in: `AGENTVFS_DEFER_FSYNC_MS=N` defers this tier — the op returns after the Tier-1 persist and a flusher thread fsyncs the pack within ≤N ms; the crash window widens by exactly that bound, Tier 3 is unaffected (`write_ref` self-syncs), and `destroy()` closes the window with a final synchronous fsync. Default 0 = the synchronous semantics above, bit-for-bit. Measured motive in baselines-config.md §4j: the fsync serve time is host durability I/O end-to-end — 388 ops × 2 fdatasync on ext4/NVMe = 2.3–5.5 s/step vs 5 ms on tmpfs.)*
- **Tier 3 — Committed.** A checkpoint serializes the working tree under one lock acquisition (the atomicity boundary against concurrent mutation) and appends the Head record. Triggers: control verb, `SIGUSR1`, `SIGTERM`, pre-fork, or an optional interval.

The crash promise follows from P3: `kill -9` at any point restarts at the last checkpoint, with everything since absent rather than partial — including the Tier-2≠Tier-3 case, where a fsync'd-but-uncheckpointed file is absent after restart, its bytes listed as orphans.

### 4.3 Live rollback and branches

Rollback rebuilds the working tree from the target root under the control lock (fully validating before any state moves), drops staged write state, appends the ref, and bumps every live inode's generation — making invalidation atomic in the guest, since entry, attribute, and data caches key on the inode incarnation. virtio-fs has no notification queue, so visibility is timeout-driven: with 1.0 s entry/attr timeouts, a running guest observes a host-initiated rollback within a bounded envelope, with zero mixed old/new observations past it. Two narrowings: within the cache window an `open()` can transiently see new content behind old size (it converges at expiry); a file descriptor pinned across a rollback of a changed file fails clean with `EIO`; and mapped pages stay stale — rollback is a new-opens claim, so running binaries need re-exec. Branches are one Head record each; `branch/select` swaps the mounted tree to another branch's head, one mounted branch per backend process.

### 4.4 Chunked writes

Whole-file staging made daemon-private memory balloon on large writes. The chunked write path splits blobs larger than 1 MiB into deduplicated 1 MiB chunk records, streams copy-up in chunk slices, and keeps at most two chunks plus one FUSE request resident per dirty handle. The result: daemon anonymous memory stays flat, a 1 MiB edit to a committed 512 MiB file grows the store by only the edited chunk instead of a whole-file copy, and the zero chunk dedups sparse extents and the all-zero file by construction. The same chunk machinery is what runtime-state snapshots reuse in §5.

## 5. The runtime-state half: snapshots as content-addressed records

The runtime-state half records the sandbox's volatile execution state the way file state is recorded. `memsnap split` parses a stock snapshot — a QEMU migration stream, or a Firecracker mem file plus vmstate — into the store (Figure 3): RAM pages become 4 KiB `chunk` records in `mem.pack`, the non-RAM device tail becomes one verbatim `mtail` record, and a per-snapshot `mman` manifest records the ramblock geometry and the page→chunk mapping; zero pages collapse to one shared record. `memsnap join` regenerates a byte-valid stream or mem file, so both VMMs restore with stock code paths.

```text
   capture — memsnap split

   stock VMM snapshot (one instant)
   QEMU migration stream, or Firecracker mem file + vmstate
     · RAM pages
     · device tail — AVFSST01: branch, tree root, mount time,
       inode & handle tables, generations
        │ split: parse · hash · verify (P5)
        ▼
   store (CAS records)
   mem.pack:  4 KiB chunk records (zero pages → one shared record)
   mtail:     device tail, verbatim
   mman:      ramblock geometry · page→chunk map · branch · fs_root
        │ the manifest's branch + fs_root name the paired
        ▼ file-state checkpoint (meta.log HEAD): one instant of
          both halves — structural (P4), not conventional

   restore — memsnap join

   store ──► verify frame · checksum · re-hash ──► byte-valid
   QEMU stream or FC mem file + vmstate ──► stock VMM restores it
   (QEMU and Firecracker both restore with stock code paths)
```

*Figure 3: Snapshot anatomy and its I/O paths. `memsnap split` parses a stock snapshot into page chunks, a verbatim device tail, and a manifest; `memsnap join` inverts the transformation, so both VMMs restore with stock code paths. The manifest's `branch`/`fs_root` fields name the paired file-state checkpoint (P4).*

The manifest is the coupling point of the two halves: `branch` and `fs_root` are lifted out of the device tail into the manifest, so the runtime image and the file-state checkpoint it pairs with are named in one content-addressed object — structural (P4), not conventional. The device tail carries the filesystem half's runtime state — the union-state blob (`AVFSST01`): branch, tree root, mount time, inode and handle tables *verbatim*, generations included — so a restored guest's dentries, file descriptors, and caches stay valid. The recording is justified by construction: zero-page collapse, delta-only second captures with no dirty-bitmap machinery, a compact bitmap-encoded manifest, and restores that pass the same consistency checks as the original captures.

## 6. Fork, lazy restore, and migration

### 6.1 Fork anatomy

Forking a running sandbox is a five-step protocol (Figure 4), shaped after AgentENV's `SandboxBackend` (`pause` → `snapshot` → `fork`):

1. **Quiesce** the guest at a boundary where no write is in flight.
2. **Capture atomically.** The daemon flushes dirty state and commits the filesystem (Tier 3); the VMM snapshot stream then carries RAM plus the union-state blob — one stream, one instant of file state and runtime state.
3. **Resume the parent.** A capture that mutated the runtime before failing is terminal, not recoverable.
4. **Fan out N children.** Each child gets a layered pack store — the parent's store read-only as a lower layer, the child's own pack for writes; dedup consults the merged view, refs are strictly child-local.
5. **Diverge copy-on-write**: file state through the layered store, runtime state through the mechanism of §6.2.

```text
   (a) fork — one HEAD per child; stores layer by reference

   child A pack                     child B pack                … child N pack
   data.pack · meta.log             data.pack · meta.log
   HEAD: branch child-A             HEAD: branch child-B
        │ ① a read misses the child layer      │ ①
        ▼                                      ▼
   parent store — read-only lower layer
   data.pack · meta.log · mem.pack
        ▲ ② writes — file edits and page dirties — land only in
        │    the child's own pack; dedup consults the merged view
   reads resolve downward: child pack → parent pack → RAFS base

   (b) lazy restore — resume before the bytes arrive

   child guest RAM — resumes from a light stream
   (ramblock geometry + small ROM regions, no main-RAM pages)
        ▲ ③ page faults (userfaultfd)
        │
   serve process (per child)
   UFFDIO_COPY · UFFDIO_ZEROPAGE (zero slots)
        │ ④ reads
        ▼
   parent's mem.pack (CAS chunk records)
   QEMU: serve process is the child QEMU's parent; uffd registration
   injected into the RAM VMAs via ptrace, deferred migration kicked
   over QMP.  Firecracker: native uffd restore; one handler serves
   the VMM's and the virtio-fs backend's uffds (VMA-scoped delivery).
```

*Figure 4: Fork topology and demand-paged restore. (a) Each child appends one HEAD to its own pack and layers over the parent store read-only: reads resolve downward, writes stay child-local. (b) Children resume from a light memory stream; a per-child serve process fills page faults from the CAS image (`UFFDIO_COPY`, or `UFFDIO_ZEROPAGE` for the zero slots).*

Fork cost is flat in rootfs size — it scales with divergence, not image size.

### 6.2 Runtime COW: resume before the bytes arrive

Eager restore gives every child a full private copy of RAM; runtime COW removes that cost. Children boot from a *light stream* (ramblock geometry and the small ROM regions, no main-RAM pages) and a per-child serve process fills their page faults from the CAS image (`UFFDIO_COPY`, or `UFFDIO_ZEROPAGE` for zero slots). On QEMU the serve process is the child QEMU's parent, injecting a userfaultfd registration into the child's RAM VMAs via ptrace (CRIU-compel style) before kicking the deferred migration over QMP; on Firecracker the serve process speaks the VMM's native uffd handshake, one handler serving *two* uffds — the VMM's and the virtio-fs backend's — because shmem uffd delivery is VMA-scoped.

That VMA scoping is the phase's load-bearing correctness finding: a mapper touching an unserved page without a registration zero-instantiates it — on Firecracker destroying the fs device's avail ring (total device death), on QEMU silently corrupting guest content. The fix is cooperative registration: the vendored nydusd registers its own uffd for its mem-table VMAs and hands the fd to the serve process before enabling vrings. The effect is the "1× + Σ(per-child touched)" memory model: a lightly loaded child materializes only the pages it touches, and lazy resume is *faster* than eager because restore no longer pays a full private copy of RAM per child.

### 6.3 Cross-host: fetch missing records, or fault them across

Content addressing turns migration into a cache problem. At fork time the source writes an immutable *export artifact* — manifest, tail, and the distinct non-zero chunk records in first-appearance order, each in a fixed-size frame — so record offsets are arithmetic in the layout. A target computes its missing set from the manifest, coalesces contiguous runs, and range-fetches only those records (through a Dragonfly proxy for piece-level P2P caching), verifying frame, checksum, and re-hash before adopting anything; a re-fork after minimal guest churn fetches only the delta.

The final composition is fault-driven migration: the child on the destination host starts running *before its runtime state has arrived anywhere on that host*. Only the manifest and tail are pre-warmed; every page fault that misses locally fetches the coalesced missing run from the origin's artifact, verifies, adopts, and serves — one fetch path for guest faults and backend DMA faults alike. Failure semantics follow P5: bounded retries, then loud death and a stalled vCPU; content is never fabricated.

The complete fetch path:

```text
   cross-host migration — fetch missing records, or fault them across

   source host
   parent store (CAS) — data.pack · meta.log · mem.pack
      │ ① export artifact: manifest · tail · distinct non-zero
      │    chunk records, each in a fixed-size frame (record
      │    offsets are arithmetic in the artifact layout)
      ▼
   transport — Dragonfly proxy (piece-level P2P caching; a second
   host forking the same snapshot rides warm pieces)
      ▼
   destination host
   child store — manifest + tail pre-warmed (ramblock geometry,
   device tail, branch · fs_root)
      │ ② compute the missing set from the manifest, coalesce
      │    contiguous runs, range-fetch only those records
      ▼
   verify frame · checksum · re-hash → adopt into the store (P5)
      │ ③ fault-driven resume: the child runs before its runtime
      │    state has arrived; every page fault that misses locally
      ▼
   child RAM — the coalesced missing run is fetched from the
   artifact, verified, adopted, and served; one fetch path serves
   guest faults and backend DMA faults alike; content is never
   fabricated
```

## 7. Application: speculative execution over VM fork

The design's consumer is the fork–explore–commit pattern: an agent speculates on the next action, forks the sandbox per candidate, explores in parallel, commits the winner, and discards the rest. The phase-10 benchmark drives this with a deterministic chess workload — a speculator predicts the actor's move, children precompute replies — so the only variable is the fork mechanism: cgroup subprocess versus forked Firecracker microVM (Figure 5).

```text
   one speculation window (fork–explore–commit)

   actor thinks
      │ ① pause at a quiescent boundary
      ▼
   parent VM (paused)
      │ ② snapshot: VMM stream + union-state blob → CAS
      │    (one instant of file state and runtime state)
      ▼
   fork per predicted candidate
      ├─► child A: applies move 1 → computes reply
      ├─► child B: applies move 2 → computes reply
      └─► child C: applies move 3 → computes reply
          (each inherits the parent's warm ponder cache
           via memory COW)
      │ ③
      ▼
   prediction hit?
      ├─ yes ──► ④ winner's result + file delta applied to the
      │           parent over vsock (file-level merge);
      │           parent checkpoints; next ply → “actor thinks”
      └─ no ───► loser children discarded (their packs dropped),
                 parent unchanged
```

*Figure 5: One speculation window — the I/O path of fork–explore–commit. The parent is paused at a quiescent boundary, snapshotted into the CAS, and forked per predicted candidate; on a hit the winner's result and file delta are applied to the parent over vsock (file-level merge), which checkpoints and moves to the next ply; on a miss the losers are discarded.*

Two findings matter beyond the benchmark. First, the value mechanism of VM fork is *state inheritance*: the forked child resumes with the parent's warm in-memory ponder cache via memory COW, so a hit costs a fraction of the cold rebuild a spawned subprocess must repay — cache-hit replies are the only way VM fork beats process spawn here. Second, the cost side is not hidden: the snapshot needs a quiescent guest, speculation cannot overlap the actor's think, and the pack store has no cross-store merge, so the winner's changes are applied to the parent's live mount at file level, then checkpointed. Trajectories and hit rates are byte-identical across mechanisms, establishing that microVM isolation does not change the workload's semantics.

## 8. Limitations and non-goals

- **Layering is exactly one level deep.** A child store layers over one read-only parent; chains do not compose, and a parent must never be compacted while children live.
- **No cross-store merge.** Branches in different stores cannot be merged; the speculative-fork workload applies the winner's changed files to the parent's live mount and checkpoints. N-way merge orchestration remains future work.
- **One mounted branch per backend process.** Multi-branch fan-out within one daemon is roadmap work, not implemented.
- **mmap staleness.** Rolled-back content stays mapped in running binaries until re-exec; rollback is a new-opens claim.
- **Fault-granular fetches go back-to-source per piece**: Dragonfly's scheduler does not engage for sub-4 MiB ranges, so they do not ride peer caches.
- **Single-writer stores.** Distribution is git-shaped: immutable objects replicate freely; mutable branch state stays node-local and moves by explicit transfer.

Non-goals: block-level COW as a direction (it forfeits file granularity and is occupied by AgentENV), a custom guest driver or protocol (stock images only), EROFS adoption (analyzed and rejected: a cold-path-only win for a delta-only rewrite), and a distributed multi-writer filesystem.

## 9. Related work

**Sandbox checkpoint/restore for agents.** DeltaBox and Crab checkpoint and restore agent sandboxes at millisecond scale, treating the sandbox as the capture unit; AgentVFS differs in making the filesystem itself the versioned substrate — file-granular checkpoint, rollback, and branch are first-class, and runtime-state snapshots dedup into the same store.
**Block-level image branching.** AgentENV (overlaybd LSMT over ublk) forks sandboxes with memory snapshots included, at block granularity; it cannot restore one file or branch one directory. AgentVFS evaluated that shape (its "Track B") and rejected it as a direction, keeping it only as a fallback on VMMs with virtio-fs.
**Lazy-loading image filesystems.** Nydus/RAFS provides the immutable, lazily fetched base and the virtio-fs transport AgentVFS consumes; eStargz and overlaybd share the read-only focus. None offers a writable, branchable layer.
**Version control.** The store borrows git's shape — content-addressed objects, refs as records, packfiles, repack-as-GC — and its durability discipline (hash-object vs ref update = Tier 2 vs Tier 3). It is not a git remote; the CAS is internal.
**Process checkpointing.** CRIU snapshots arbitrary processes; AgentVFS snapshots whole VMs through stock VMM machinery and never inspects process internals.
**Speculative execution for agents.** The Speculative Actions framework (fork–explore–commit with a verifier) is the workload the phase-10 gate realizes on real VM fork; the "Fork, Explore, Commit" OS-primitives argument motivates the design.

## Pointers

- Master research sequence and decision gates: `docs/explore.md`
- Per-phase design specs (phases 1–10, with gate results): `docs/superpowers/specs/`
- Implementation: `src/agentvfs/` (crate), `src/vendor/nydus/` (vendored daemon, local changes in marked blocks), `thirdparty/firecracker` (virtio-fs device fork)
- Predecessor: the C++ AgentVFS (`src/cas/`), whose CAS formats this crate preserves byte-for-byte (conformance Gate 1); it remains the desktop (macOS/Windows) path
- Gate harnesses: `scripts/gate*.sh`; speculative-fork benchmark: `benchmarks/speculative-chess/`
