# AgentVFS as a Writable Branchable Layer over RAFS

- Status: proposed research sequence (revision 2)
- Branch baseline: `explore` at `d17c2e0`
- Date: 2026-07-28
- Supersedes: revision 1, "QEMU-First Research Sequence: Direct AgentVFS vhost-user-fs"

## Decision

AgentVFS becomes the **writable, branchable, checkpointable layer** inside a Nydus
virtio-fs daemon. Nydus owns cold immutable data and the virtio transport;
AgentVFS owns everything mutable.

```text
QEMU guest virtio-fs
  -> QEMU vhost-user-fs frontend
  -> nydusd (--features virtiofs) vhost-user backend
  -> fuse-backend-rs FileSystem trait
  -> agentvfs crate   <-- the writable branchable layer (new)
  -> RafsSuper + BlobDevice (immutable base)  |  ObjectStore (mutable CAS)
```

Four decisions define this revision:

1. **AgentVFS is the writable layer, not a whole filesystem.** RAFS is read-only
   by construction. Nydus fills the writable slot with `PassthroughFs` over a
   host directory. AgentVFS replaces `PassthroughFs`. This is the one slot where
   AgentVFS's checkpoint/branch/rollback engine is the differentiator.
2. **Skip `OverlayFs`.** The `agentvfs` crate implements
   `fuse_backend_rs::api::filesystem::FileSystem` directly and consumes
   `RafsSuper` as its own base layer. Stacking `OverlayFs` over `WorkingTree`
   would run two union engines with two whiteout models.
3. **Vendor, don't submodule.** Required Nydus sources are copied into the
   AgentVFS source tree under `src/vendor/nydus/` with provenance recorded.
4. **Two snapshot tracks, one gate.** Track A (virtio-fs semantics) and Track B
   (block device) are pursued to a decision point, not sequenced.

Rejected, unchanged from revision 1: exporting an AgentVFS FUSE mount through
`virtiofsd` or `PassthroughFs`. That retains two userspace filesystem layers and
proves nothing.

## Research Question

Can a writable AgentVFS layer over an immutable RAFS base provide file-granular
checkpoint, rollback, and branch semantics to a running guest sandbox, at
acceptable overhead, with sandbox-level (memory + filesystem) snapshot and fork?

Hypotheses, in decreasing order of confidence:

1. **Transport and cold-read are solved.** Nydus already provides vhost-user-fs,
   the inode model, chunk-addressed lazy loading, and remote/P2P backends.
   AgentVFS should consume these, not rebuild them.
2. **The writable branchable layer is the open problem.** No existing lazy-loading
   image filesystem (RAFS, overlaybd, eStargz) offers checkpoint/branch/rollback
   of the mutable layer. This is where AgentVFS's contribution is defensible.
3. **Rollback under a running guest is the load-bearing unknown.** Guest page and
   dentry caches must be invalidated for host-initiated rollback to be visible
   and safe. If this fails, "live rollback" degrades to "rollback across restart"
   and the value claim weakens substantially.
4. **Sandbox snapshot is a fork in the road, not a later phase.** virtio-fs and
   block-device paths have different snapshot maturity. The choice determines the
   architecture and must be gated early.

## Value Claim

The claim is **not** "removing a host FUSE layer is faster." That is a
constant-factor plumbing win measured against a baseline nobody deploys.

The claim is: **file-granular branch, checkpoint, and rollback of a running
sandbox's filesystem, with CAS dedup across sandboxes, on top of a lazy-loaded
immutable base.**

Primary metrics follow from that claim:

- time and bytes to fork the *N*th sandbox from a shared base;
- rollback latency with the guest running;
- physical bytes for *N* branched rootfs images;
- checkpoint latency under write load.

Latency versus native ext4/virtio-blk is a **budget, not a goal**: virtio-fs over
virtqueues will not beat an in-kernel filesystem on a block device at metadata
operations. The target is "within a stated factor on the workload," not "faster."

## Verified Implementation Facts

All facts below were checked against the pinned trees on 2026-07-28.

### QEMU: vhost-user-fs migration is supported

Pinned at `299e7557ed` (2026-07-27), version 11.0.91.

`hw/virtio/vhost-user-fs.c` implements full migration:

- `vuf_save_state` / `vuf_load_state` call `vhost_save_backend_state` /
  `vhost_load_backend_state` (lines 310, 334);
- `vuf_check_migration_support` gates on `vhost_supports_device_state` (line 361);
- `vuf_backend_vmstate` subsection wires them into the device VMState (line 392);
- `hw/virtio/vhost-user.c` implements `VHOST_USER_SET_DEVICE_STATE_FD` (42) and
  `VHOST_USER_CHECK_DEVICE_STATE` (43), negotiated via
  `VHOST_USER_PROTOCOL_F_DEVICE_STATE`.

**This closes the largest open question from revision 1.** QEMU can migrate and
snapshot a vhost-user-fs device, provided the backend implements device-state
transfer. Revision 1 assumed this was unsupported and deferred snapshot to
"deployment engineering." It is not unsupported; it is a backend feature to
implement.

Caveat: `vuf_is_internal_migration` returns `true` unconditionally with a `TODO`
for external migration (line 355). Only the internal (through-QEMU) path is
exercised.

### Nydus: transport present, device-state absent

Pinned at `e3190057` (2026-07-26).

Present and reusable:

- `src/bin/nydusd/virtiofs.rs` (428 lines) — `VhostUserFsBackend`, queue
  processing, `vhost-user-backend`, `GuestMemoryAtomic`, `FsCacheReqHandler`
  for DAX;
- `rafs/src/fs.rs:578` — `impl FileSystem for Rafs`, read-only: `lookup`,
  `getattr`, `read`, `open`, `readdir`, `readdirplus`, `getxattr`, `listxattr`,
  `statfs`, `access`, `forget`, `batch_forget`. **No `write`, `create`, `unlink`,
  `mkdir`, `setattr`, `rename`;**
- `rafs/src/metadata/mod.rs:723` — `RafsSuper` with `get_inode`, `ino_from_path`,
  `walk_directory`, `path_from_ino`, `create_blob_device`;
- `storage/src/backend/` — registry, OSS, S3, http-proxy, localdisk, localfs;
- `storage/src/cache/` — filecache, fscache, dedup, worker, state;
- `service/src/fs_service.rs:296` — `fs_backend_factory`, the composition point;
- `service/src/block_device.rs` — RAFSv6 as a block device (EROFS-mountable);
- `service/src/block_uffd.rs` (2026) — userfaultfd page-fault service,
  **"Protocol (JSON + fd format, Firecracker compatible)"**, daemon and
  embeddable `UffdCore` modes;
- `service/src/fs_cache.rs` — EROFS-over-fscache: no FUSE, no virtio-fs on the
  data path;
- `builder/src/directory.rs` — `DirectoryBuilder`, builds a RAFS image from a
  directory tree;
- `service/src/upgrade.rs` — `Vfs::save_to_bytes` / `restore_from_bytes` via
  `fuse-backend-rs` `persist` feature.

Absent:

- **No `VHOST_USER_SET_DEVICE_STATE_FD` support.** Grep for `DEVICE_STATE` across
  `src/bin/nydusd/virtiofs.rs` and `service/src/` returns nothing. `vhost` 0.15.0
  and `vhost-user-backend` 0.21.0 are pinned; whether they expose the callback
  must be checked at spike time.
- No writable CAS layer. `service/src/fs_service.rs:296-370` composes
  `OverlayFs(upper = PassthroughFs(host dir), lower = [Rafs])`. The upper is a
  plain host directory: no CAS, no checkpoint, no branch, no rollback.

The dependency stack is `fuse-backend-rs 0.14.0`, `vhost 0.15.0`,
`vhost-user-backend 0.21.0`, `virtio-queue 0.17.0`, `vm-memory =0.17.1`. Nydus
pins Rust 1.94.0.

### Kata: a boot harness, with a hypervisor constraint

Pinned at `38416f78e` (2026-06-10).

- `virtcontainers/nydusd.go` launches `nydusd virtiofs --apisock ...`;
- `qemu.go:965` and `clh.go:348` construct it. **`fc.go` contains no nydus
  references** — Kata + Nydus means QEMU or Cloud Hypervisor, not Firecracker;
- `vm.Save()` → `hypervisor.SaveVM()` → `qemu.go:2900` uses QMP migrate-to-file
  (`ExecSetMigrateArguments`), so Kata's VM templating rides the same migration
  path that requires backend device-state support.

**Decision: QEMU directly, not Kata.** Kata brings containerd, CRI, and an
opinionated lifecycle for a guest kernel and initramfs that can be obtained more
cheaply. Kata remains a fallback if guest-image assembly proves costly, and a
deployment target later.

### AgentENV: the pattern to follow

- `storage/overlaybd/` is a **33,196-line Rust reimplementation** of the overlaybd
  LSMT format — not FFI, not a submodule link;
- `src/sandbox/backend.rs:214-228` — `SandboxBackend` trait with
  `pause`/`resume`/`snapshot`/`fork`, and a `SandboxCaptureError::Terminal`
  distinction for "capture mutated the runtime before failing";
- `src/sandbox/firecracker/sandbox.rs:233` — `fork` = pause → capture config →
  resume source → build children from snapshot config → start concurrently;
- rootfs reaches Firecracker as **virtio-blk via ublk**, sidestepping vhost-user-fs
  snapshot entirely;
- `src/p2p/` uses iroh; no Dragonfly dependency.

The relevant precedent: AgentENV reimplemented the *format* it needed in Rust
rather than linking C++. That is the model for the `agentvfs` crate.

### AgentVFS: what exists

21,074 lines of C++ src, 13,602 lines of tests.

| Area | LOC |
|---|---|
| Core storage/branch engine | 3,674 |
| Platform adapters (libfuse3 / fuse-t / WinFsp) | 2,375 |
| Control plane | 5,207 |
| Telemetry (eBPF / fanotify / ptrace / LD_PRELOAD) | 3,093 |
| Runtime/snapshot | 2,930 |

`src/cas/platform/linux/fuse_adapter.cpp` uses the **high-level** libfuse API
(`FUSE_USE_VERSION 31`, `fuse_operations`, path-based, `fuse_get_context()->pid`
for branch selection). `WorkingTree` is a flat `std::map<path, entry>`.
`InodeMap` maps `(dev, ino, gen)` → path for *source* files; it is not a nodeid
table.

### Format gaps in the current CAS

`WorkingTreeEntry` is `{kind, hash, mode}`; tree entries serialize as
`(name, mode, EntryKind, Hash)`; `EntryKind` is `Blob | Tree | Symlink | Deleted`.

Verified absent, and required for a rootfs:

- **Hardlinks** — no link identity in the entry format, no `.link` operation in
  the op table (`fuse_adapter.cpp:678-701`). Every distro rootfs uses them.
- **xattrs** — zero support; the macOS adapter documents them as deliberately
  `ENOSYS` (`fuse_t_adapter.cpp:484`). `security.capability` alone breaks setcap
  binaries; SELinux and POSIX ACL xattrs matter on RHEL-family guests. RAFS
  implements `getxattr`/`listxattr`, so the writable layer must not lose what the
  base represents.
- **Device nodes, FIFOs, sockets** — no `mknod`, no `EntryKind` variant.
  devtmpfs covers `/dev`, but `dpkg` and `rpm` create device nodes, and ordinary
  software creates unix sockets inside the tree.
- **Whole-file blobs** — bootstrap reads whole files; dirty flush writes a whole
  new blob (`bootstrap.cpp`, `write_buffer.cpp`, `daemon.cpp`).

These are addressed **once**, in the Rust port, together with chunk addressing —
not as a later migration.

## Vendoring Policy

Nydus sources are **copied into the AgentVFS tree**, not submoduled.

Layout:

```text
src/vendor/nydus/
  README.md          # upstream commit, date, list of files, local changes
  rafs/              # metadata, chunk, layout — RafsSuper and inode traits
  storage/           # backend, cache, device, meta
  service/           # virtiofs backend, fs_service composition, block_uffd
  api/               # config types
  utils/             # digest, compress, metrics
```

Rules:

1. **Preserve SPDX headers verbatim.** Every copied file carries
   `SPDX-License-Identifier: (Apache-2.0 AND BSD-3-Clause)` and Ant Group /
   Alibaba Cloud / Intel copyright lines. These stay untouched.
2. **Record provenance.** `src/vendor/nydus/README.md` states the upstream commit
   (`e3190057`, 2026-07-26), the copy date, the file list, and every local
   modification with rationale.
3. **Copy only what is reachable.** Start from `rafs`, `storage`, `service`,
   `api`, `utils`. `builder` is a build-time tool — vendor `builder/src/directory.rs`
   only if base-image generation must be in-tree; otherwise invoke upstream
   `nydus-image` as an external binary in the harness.
4. **Segregate local changes.** Modifications to vendored files go in clearly
   marked blocks so re-syncing upstream stays tractable.
5. `thirdparty/nydus` remains for reference and diffing. It is not a build input.

Licensing is compatible: Nydus is `Apache-2.0 OR BSD-3-Clause` (workspace,
`rafs`, `storage`, `utils`, `api`) or `Apache-2.0` (`service`, `builder`,
`upgrade`); AgentVFS is Apache-2.0. NOTICE must attribute the vendored code.

## The `agentvfs` Crate

A new Rust crate at `src/agentvfs/`. It implements
`fuse_backend_rs::api::filesystem::FileSystem` and owns all mutable state.

```rust
pub struct AgentVfs {
    base: Option<Arc<RafsSuper>>,   // immutable lower; None for a bare tree
    device: Option<BlobDevice>,     // chunk reads for base files
    store: ObjectStore,             // mutable CAS (Rust port)
    tree: RwLock<WorkingTree>,      // COW overlay (Rust port)
    inodes: InodeTable,             // nodeid + generation + refcount
    handles: HandleTable,
    branch: BranchId,               // one branch per backend process, initially
}

impl FileSystem for AgentVfs {
    type Inode = u64;
    type Handle = u64;
    // lookup/forget/batch_forget/getattr/setattr/read/write/create/unlink/
    // mkdir/rmdir/rename/symlink/readlink/open/release/opendir/readdir/
    // readdirplus/releasedir/statfs/getxattr/setxattr/listxattr/removexattr/
    // link/mknod/fsync/flush/fallocate
}
```

Resolution order for any path: `WorkingTree` delta (including tombstones) →
`WorkingTree` base → `RafsSuper`. Reads of unmodified base files go through
`BlobDevice`, inheriting chunking, caching, prefetch, and remote backends. Writes
copy up into `WorkingTree` and land in `ObjectStore`.

**No `OverlayFs`.** `WorkingTree` already implements COW with tombstones; its
`base_authoritative_` flag already models "fall through to a lower source."
Extending that to fall through to `RafsSuper` is a smaller change than
reconciling two whiteout models.

Design constraints:

- **Inode table is new work.** virtio-fs requires nodeid + generation with
  `lookup`/`forget` refcounting, `readdirplus`, and correct behaviour for rename
  and unlink of open nodeids. AgentVFS has never had this layer; `InodeMap` is
  not it. FORGET refcount errors are the likeliest source of leaks and crashes.
- **Branch selection is explicit.** `fuse_get_context()->pid` and cgroup routing
  are meaningless across a VM boundary. One branch per backend process initially;
  a session token later. This is roadmap L1.2 arriving by another road.
- **Entry format extends here.** Hardlink identity, xattr storage, special-file
  `EntryKind` variants, and chunk-addressed blobs land in the Rust port, once.

### Language and scope

Rust, for this crate only:

- `fuse-backend-rs`, `vhost-user-backend`, `virtio-queue`, `vm-memory` have no
  C++ equivalent. Writing a C++ vhost-user-fs backend means hand-rolling
  libvhost-user plus `<linux/fuse.h>` dispatch — work that is already done in
  Rust in a tree we are vendoring.
- The backend parses guest-controlled FUSE messages on the host. It is the
  security boundary for an untrusted-agent microVM. This is why virtiofsd was
  rewritten in Rust.
- AgentENV is Rust; convergence gets cheaper.

Not a rewrite of AgentVFS:

| Area | Disposition |
|---|---|
| Core storage/branch engine (3,674 LOC) | **Port to Rust** — becomes the crate |
| Platform adapters (2,375) | **Keep C++** — macOS/Windows have no virtio-fs |
| Control plane (5,207) | **Keep C++** initially; talk over the control socket |
| Telemetry (3,093) | **Keep C++** — orthogonal, host-side |
| Runtime/snapshot (2,930) | **Port later**, after the Track A/B gate |

Accepted cost: two implementations of the CAS format. Mitigated by
**cross-implementation conformance tests** — the same source tree must produce
the same blake3 root hash from the C++ and Rust implementations. The existing
13,602 lines of tests are the oracle.

Rejected alternative: a C ABI around the C++ core called from the Rust
`FileSystem` impl. Cheaper up front, but it puts C++ memory-unsafety back on the
guest-facing parse path and forfeits the main safety argument.

## Snapshot: Two Tracks, One Gate

QEMU supports vhost-user-fs migration; Nydus's backend does not implement
device-state transfer. That gap is the decision point.

### Track A — virtio-fs, semantics-first

AgentVFS as the writable `FileSystem` in nydusd. File-granular branch,
checkpoint, and rollback, visible to a running guest.

Snapshot requires implementing `VHOST_USER_SET_DEVICE_STATE_FD` and
`VHOST_USER_CHECK_DEVICE_STATE` in the nydusd backend: serialize inode table,
open handles, branch id, and dirty state; restore on the far side.
`fuse-backend-rs`'s `persist` feature and `Vfs::save_to_bytes` are a starting
point. Whether `vhost-user-backend 0.21.0` exposes the callback is an open
question for the spike.

Keeps: file granularity, guest-visible rollback, CAS dedup at file level.
Risks: device-state implementation is unproven; live cache invalidation unproven.

### Track B — block device, snapshot-first

AgentVFS materializes branch state through `service/src/block_device.rs` or
`service/src/block_uffd.rs`, presented as virtio-blk. VM snapshot and fork work
today, on the path AgentENV already validated with overlaybd + ublk.
`block_uffd.rs` is Firecracker-snapshot-protocol compatible and has an
embeddable `UffdCore` mode.

Keeps: working sandbox snapshot/fork, Firecracker compatibility, AgentENV
convergence.
Loses: file granularity and guest-visible rollback — the guest sees a block
device, so rollback means swapping the device, not mutating a live tree.

### The gate

These are not sequential phases. Write down, before starting, **which property
you would sacrifice**: file granularity (choose B) or working snapshot today
(choose A). Phase 0 and Phase 4 supply the evidence.

### Quiescence applies to both

A snapshot taken mid-write captures guest page cache the backend has never seen,
producing a torn tree. Guest quiescence is required on both tracks. AgentVFS
already has the primitive: the cooperative `agentvfs_runtime_boundary()` model.
The interface shape to copy is AgentENV's `SandboxBackend`: `pause` → `snapshot`
→ `fork`, including the terminal-vs-recoverable capture error distinction.

## Research Sequence

### Phase 0 — Spike: answer the three unknowns (days, not weeks)

Before any porting. Three independent questions, each capable of redirecting the
project:

1. **Does the stack boot?** Build vendored nydusd with `--features virtiofs`,
   build a RAFS image from a directory with upstream `nydus-image`, boot a QEMU
   guest with `CONFIG_VIRTIO_FS` against it. Confirms transport, image build, and
   guest mount in one shot.
2. **Is host-side mutation visible to a running guest?** Mutate a file behind the
   guest's back; read it from the guest under each cache mode. `cache=none`
   cripples mmap, which is required to exec binaries, so caching is not optional.
   This is the live-rollback question, and it gates Track A.
3. **Can the backend implement device state?** Inspect `vhost 0.15.0` /
   `vhost-user-backend 0.21.0` for `SET_DEVICE_STATE_FD` support. If the crates
   do not expose it, cost the patch.

Deliverable: a written answer to each, and a Track A/B recommendation.

### Phase 1 — Vendor Nydus

Copy `rafs`, `storage`, `service`, `api`, `utils` into `src/vendor/nydus/` under
the vendoring policy above. Build them in-tree. Record provenance. No behavioural
changes yet.

Deliverable: `cargo build` produces a working nydusd equivalent from vendored
sources.

### Phase 2 — The `agentvfs` crate: core port

Port `WorkingTree`, `ObjectStore`, `tree_serialize`, `commit`, `checkpoint`, and
`gc` to Rust, extending the entry format in the same change: hardlink identity,
xattr storage, special-file kinds, chunk-addressed blobs.

Deliverable: conformance tests proving the Rust and C++ implementations produce
identical blake3 root hashes for the same source tree.

### Phase 3 — `impl FileSystem for AgentVfs`

Inode table with generation and FORGET refcounting; handle table; the three-level
resolution order; base reads via `BlobDevice`. Read-only first, then mutation.

Compose it into `fs_backend_factory` as a new `FsBackendType`, replacing the
`OverlayFs`/`PassthroughFs` composition.

Deliverable: unit-testable filesystem operations without mounting anything, plus
a guest that mounts and reads a RAFS base through the AgentVFS layer.

### Phase 4 — Boot and mutate

Boot a minimal guest from the layer. Then implement and test mutation in
increasing scope: metadata and small files; executable replacement; source
builds and archive extraction; package managers and databases; large and sparse
files; random writes.

Define the durability contract **before** optimizing it: what a guest `FSYNC`
guarantees, what a backend crash loses, when a tree/ref checkpoint is required.

Deliverable: boot-to-first-command measurements; a read/write workload with
explicit crash and restart results; the documented tmpfs/devtmpfs/procfs/sysfs
path list.

### Phase 5 — Control plane and live rollback

Expose checkpoint, rollback, branch-create, branch-select, and status over vsock
or a host control socket — never overloaded onto ordinary filesystem operations.

Correctness tests: rollback with open guest handles; stale-handle behaviour;
checkpoint with I/O in flight; backend restart from a committed ref; control-channel
authorization and branch isolation.

**This phase resolves Phase 0's question 2 definitively.** If live rollback is
not achievable, record the degraded claim ("rollback across restart") and
re-evaluate the value proposition before continuing.

### Phase 6 — Track A/B gate on snapshot

Decide using Phase 0 and Phase 5 evidence. Then implement one:

- **A:** `SET_DEVICE_STATE_FD` / `CHECK_DEVICE_STATE` in the nydusd backend;
  serialize inode table, handles, branch, dirty state; test QEMU
  snapshot/restore and migrate-to-file.
- **B:** materialize branch state through `block_device` or `block_uffd`;
  present as virtio-blk; test VMM snapshot and fork.

Either way, integrate with the cooperative quiescence boundary and adopt the
`pause`/`snapshot`/`fork` interface shape.

Deliverable: sandbox fork — memory plus filesystem — with timing.

### Phase 7 — Performance gate

Controls, each answering a distinct question:

- native ext4 + virtio-blk — native block/filesystem baseline;
- stock nydusd virtiofs (RAFS read-only, no AgentVFS) — the cost of our layer;
- upstream `virtiofsd` over a host directory — virtio-fs transport baseline.

Measure, primary first:

- Nth-sandbox fork time and bytes; physical bytes for N branched rootfs;
- rollback latency with the guest running; checkpoint latency under write load;
- boot-to-first-command; filesystem-ready latency;
- p50/p95/p99 lookup, stat, open, readdir, read, write, create, rename, unlink;
- sequential and random 4 KiB / 1 MiB / large-file I/O;
- build, archive, package-install, and database workloads;
- CPU, context switches, page faults, guest RSS, host RSS;
- CAS bytes, physical bytes, write amplification;
- cold/warm bytes, cache hit rate, origin traffic once remote storage is on.

### Phase 8 — Dragonfly

Configuration, not implementation. Nydus reaches Dragonfly's `dfdaemon` through
its existing `storage/src/backend/http_proxy.rs`. The Go manager and scheduler in
`thirdparty/dragonfly` are deployment components; the Rust peer client lives in
`dragonflyoss/client` and is only vendored if the peer protocol must change.

Measure cold/warm boot bytes, cache hit rate, origin traffic, peer traffic, tail
latency; test origin, peer, and backend failure.

### Phase 9 — Optional: Firecracker, Kata, DAX, fscache

Only after Phase 7. Each is a deployment or optimization track:

- **Firecracker** has no virtio-fs device (`devices/virtio/` has no `fs`), but has
  device-agnostic vhost-user plumbing (`vhost_user.rs`:
  `VhostUserHandleBackend`, `setup_backend`) and vhost-user-blk **with snapshot**
  (`block/vhost_user/persist.rs`). Track B lands here almost free; Track A needs
  a new device.
- **Kata** as a deployment target — QEMU or Cloud Hypervisor only.
- **DAX** via `FsCacheReqHandler`, already present in the vendored backend.
- **EROFS-over-fscache** (`service/src/fs_cache.rs`) removes FUSE and virtio-fs
  from the data path entirely, for read-mostly workloads.

## Decision Gates

- **Gate 0 — Spike.** Guest boots on stock vendored nydusd; live-invalidation and
  device-state questions answered in writing.
- **Gate 1 — Conformance.** Rust and C++ cores agree on root hashes.
- **Gate 2 — Read path.** Guest reads a RAFS base through the AgentVFS layer;
  lookup, attributes, traversal, symlinks, executables, repeated opens correct.
- **Gate 3 — Boot.** Minimal guest boots and runs a command from the layer.
- **Gate 4 — Mutation and durability.** Writes, renames, checkpoints, restart,
  and crash behaviour match the declared contract.
- **Gate 5 — Live rollback.** Host-initiated rollback is visible and safe to a
  running guest, or the degraded claim is recorded.
- **Gate 6 — Snapshot.** Sandbox fork (memory + filesystem) works on the chosen
  track.
- **Gate 7 — Performance.** Fork/rollback/dedup metrics justify the layer; latency
  within the stated budget.

## Failure Conditions

Declared in advance:

- the inode/handle model cannot maintain correctness under FORGET and rename;
- guest boot requires filesystem semantics the extended format cannot express;
- live rollback is unachievable **and** rollback-across-restart is judged too weak
  to justify the work;
- neither snapshot track produces a working sandbox fork;
- the AgentVFS layer's overhead over stock RAFS exceeds the stated budget;
- CAS write amplification makes the target workload unusable.

## Non-Goals

- AgentENV integration (convergence is a possible outcome, not a requirement);
- multi-writer distributed filesystem semantics — distribution is **git-shaped**:
  immutable CAS objects replicate freely (fetch/cache/P2P, no consistency
  problem); mutable branch state stays node-local and moves by explicit ref
  push/pull;
- a new `virtio-agentvfs` driver — virtio-fs already carries arbitrary FUSE
  opcodes, and a custom device means an out-of-tree guest driver forever, killing
  every stock-image story. AgentVFS control verbs go on vsock;
- multiple guest branches in one backend process (initially);
- replacing the C++ FUSE/fuse-t/WinFsp adapters.

## Threat Model

The point of a microVM is isolation from untrusted agent code. The backend parses
guest-controlled FUSE messages on the host and is therefore the weakest link.

- one backend process per VM;
- seccomp and namespace confinement for the backend;
- fuzz the request parser;
- Rust for the parse path (this is a primary reason for the language choice);
- the control channel authenticates and enforces branch isolation.

## Expected Progression

```text
spike (boot / invalidation / device-state)
  -> vendor nydus
  -> agentvfs crate: core port + format extension
  -> impl FileSystem: inode table, resolution order
  -> boot + mutate + durability contract
  -> control plane + live rollback   <-- value claim stands or falls
  -> Track A/B gate: snapshot + fork
  -> performance gate
  -> dragonfly (config)
  -> optional: firecracker / kata / DAX / fscache
```

## References

Verified in-tree:

- [QEMU vhost-user-fs device + migration](../thirdparty/qemu/hw/virtio/vhost-user-fs.c)
- [QEMU vhost-user device-state protocol](../thirdparty/qemu/hw/virtio/vhost-user.c)
- [Nydus virtiofs backend](../thirdparty/nydus/src/bin/nydusd/virtiofs.rs)
- [Nydus RAFS filesystem (read-only)](../thirdparty/nydus/rafs/src/fs.rs)
- [Nydus RafsSuper](../thirdparty/nydus/rafs/src/metadata/mod.rs)
- [Nydus fs_backend_factory (composition point)](../thirdparty/nydus/service/src/fs_service.rs)
- [Nydus block device export](../thirdparty/nydus/service/src/block_device.rs)
- [Nydus UFFD service (Firecracker-compatible)](../thirdparty/nydus/service/src/block_uffd.rs)
- [Nydus EROFS/fscache handler](../thirdparty/nydus/service/src/fs_cache.rs)
- [Nydus directory builder](../thirdparty/nydus/builder/src/directory.rs)
- [Kata nydusd integration](../thirdparty/kata-containers/src/runtime/virtcontainers/nydusd.go)
- [Kata QEMU SaveVM](../thirdparty/kata-containers/src/runtime/virtcontainers/qemu.go)
- [AgentENV SandboxBackend trait](../thirdparty/AgentENV/src/sandbox/backend.rs)
- [AgentENV Firecracker fork](../thirdparty/AgentENV/src/sandbox/firecracker/sandbox.rs)
- [Firecracker vhost-user plumbing](../thirdparty/firecracker/src/vmm/src/devices/virtio/vhost_user.rs)
- [AgentVFS Linux FUSE adapter](../src/cas/platform/linux/fuse_adapter.cpp)
- [AgentVFS WorkingTree](../src/cas/working_tree.h)
- [AgentVFS ObjectStore](../src/cas/object_store.h)
- [AgentVFS roadmap](roadmap.md)

External:

- [Virtio-fs specification](https://github.com/oasis-tcs/virtio-spec/blob/master/device-types/fs/description.tex)
- [Linux virtio-fs documentation](https://www.kernel.org/doc/html/latest/filesystems/virtiofs.html)
- [fuse-backend-rs](https://github.com/cloud-hypervisor/fuse-backend-rs)
- [Dragonfly](https://d7y.io/)
