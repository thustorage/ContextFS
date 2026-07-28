# AgentVFS as a Writable Branchable Layer over RAFS

- Status: proposed research sequence (revision 2)
- Branch baseline: `explore` at `d17c2e0`
- Date: 2026-07-28
- Supersedes: revision 1, "QEMU-First Research Sequence: Direct AgentVFS vhost-user-fs"

## Decision

AgentVFS becomes the **writable, branchable, checkpointable layer** inside a Nydus
virtio-fs daemon. Nydus owns cold immutable data and the virtio transport;
AgentVFS owns everything mutable. The target capability is **forking a running
sandbox — memory and filesystem together** — with the filesystem half branching by
reference instead of by copy.

```text
guest  ──virtio-fs──▶  nydusd  ──▶  agentvfs        (new: mutable, branchable)
                                    ├─ ObjectStore  (writes)
                                    └─ RafsSuper    (immutable base, lazy)
```

Only one box is new. The transport (`guest ─ nydusd`) is vendored as-is; the
`agentvfs` crate slots into the writable position via `fuse-backend-rs`'s
`FileSystem` trait, where Nydus currently puts `PassthroughFs` over a host
directory.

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

Rejected: exporting an AgentVFS FUSE mount through
`virtiofsd` or `PassthroughFs`. That retains two userspace filesystem layers and
proves nothing.

## Research Question

Can a running sandbox be forked — memory and filesystem together — in
milliseconds and near-zero bytes, using a writable AgentVFS layer over an
immutable RAFS base, while that layer also provides file-granular checkpoint,
rollback, and branch semantics at acceptable overhead?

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
4. **Sandbox fork is the payoff, and atomicity is its hard part.** Filesystem
   branching and VMM memory snapshot are individually tractable. Making them
   consistent with each other — one instant, one guest, no torn state — is the
   unsolved piece. virtio-fs and block-device paths differ in snapshot maturity,
   so the transport is gated early, but **both tracks must deliver fork.**

## Value Claim

The claim is **not** "removing a host FUSE layer is faster." That is a
constant-factor plumbing win measured against a baseline nobody deploys.

The claim is: **fork a running sandbox — memory *and* filesystem — in
milliseconds and near-zero bytes, then checkpoint, branch, and roll back its
filesystem at file granularity, on top of a lazy-loaded immutable base.**

A filesystem checkpoint alone is not a sandbox checkpoint: guest memory holds the
rest of the state. The two halves have to compose, and each half is useless
without the other:

- **VMM snapshot without CAS branching** duplicates the whole rootfs per child.
  Fork cost scales with image size, so *N* children cost *N* rootfs copies.
- **CAS branching without VMM snapshot** forces every child to boot cold and
  re-derive its own in-memory state — process tables, JIT caches, loaded models,
  open connections.
- **Together**: a paused sandbox forks into *N* children that each resume from
  the parent's exact memory image and share the parent's filesystem by reference,
  diverging copy-on-write.

That combination is the reason to do this work. It is what
`docs/SpeculativeActions.pdf` needs — fork, explore, commit or discard — and it is
what `benchmarks/speculative-chess` currently approximates with processes and
cgroups instead of hardware isolation.

Primary metrics follow from that claim:

- time and bytes to fork the *N*th sandbox from a running parent (memory + fs);
- physical bytes for *N* forked sandboxes versus *N* independent ones;
- rollback latency with the guest running;
- checkpoint latency under write load;
- resume-to-first-useful-work for a forked child versus a cold boot.

Latency versus native ext4/virtio-blk is a **budget, not a goal**: virtio-fs over virtqueues will not beat an in-kernel filesystem on a block device at metadata operations. The target is "within a stated factor on the workload," not "faster."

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

### Nydus: transport present, device-state unimplemented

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

- **No `VHOST_USER_SET_DEVICE_STATE_FD` support in nydusd.** Grep for
  `DEVICE_STATE` across `src/bin/nydusd/virtiofs.rs` and `service/src/` returns
  nothing, and `virtiofs.rs:167` advertises only
  `VhostUserProtocolFeatures::MQ | BACKEND_REQ`. This is a nydusd gap, not a
  dependency gap — see below.
- No writable CAS layer. `service/src/fs_service.rs:296-370` composes
  `OverlayFs(upper = PassthroughFs(host dir), lower = [Rafs])`. The upper is a
  plain host directory: no CAS, no checkpoint, no branch, no rollback.

### The pinned crates already expose device state (Phase 0 Q3: answered)

Checked against the crates pinned in `thirdparty/nydus/Cargo.lock`, downloaded and
read at their exact versions.

`vhost 0.15.0`:

- `SET_DEVICE_STATE_FD = 42`, `CHECK_DEVICE_STATE = 43`
  (`src/vhost_user/message.rs:168,171`);
- `VhostUserProtocolFeatures::DEVICE_STATE = 0x0008_0000` (`message.rs:436`);
- `VhostTransferStateDirection` (SAVE/LOAD) and `VhostTransferStatePhase`
  (STOPPED) enums with validation (`message.rs:919,930`).

`vhost-user-backend 0.21.0`:

- `VhostUserBackend::set_device_state_fd(&self, direction, phase, file) ->
  Result<Option<File>>` and `check_device_state(&self) -> Result<()>`
  (`src/backend.rs:160,177`), both with **default implementations returning
  `ErrorKind::Unsupported`** — which is exactly why nydusd compiles today without
  them;
- request routing already wired in `src/handler.rs:660,671`;
- blanket forwarding impls for `Arc<T>`, `Mutex<T>`, `RwLock<T>` wrappers
  (`backend.rs:402,492,584`) — so the existing `Arc<Mutex<VhostUserFsBackend>>`
  shape needs no restructuring.

The trait doc states the contract precisely: "this function must not block during
transfer, i.e. I/O to/from `file` must be done outside of this function."

**No patch to any dependency is required.** Track A's snapshot work is: override
two defaulted trait methods, add `DEVICE_STATE` to the advertised
`protocol_features`, and serialize AgentVFS state to the passed fd off the request
path. This is the single largest scope reduction of this revision — the cost line
in the Track A/B table moves from "unproven protocol work in a pinned dependency"
to "implement a documented trait method."

### virtio-fs has no notification queue (Phase 0 Q2: mechanism answered, negatively)

The same source-reading method answers the mechanism half of Q2 before any VM is
booted, and the answer constrains the design.

Host-initiated cache invalidation in FUSE uses unsolicited
`FUSE_NOTIFY_INVAL_INODE` / `FUSE_NOTIFY_INVAL_ENTRY` messages — server-to-kernel,
outside the request/response flow. `fuse-backend-rs 0.14.0` implements them:

- `Server::notify_inval_entry` (`src/api/server/sync_io.rs:30`),
  `notify_inval_inode` (`:62`), `notify_resend` (`:95`).

All three are `#[cfg(feature = "fusedev")]` and take a `FuseDevWriter`. There is
no `virtiofs` equivalent — grep for `notify` under `src/transport/virtiofs/`
returns nothing. The API exists only for `/dev/fuse`.

QEMU 11.0 confirms this is a transport-level gap, not a crate omission:
`vhost-user-fs.c:248-257` creates one hiprio queue plus `num_request_queues`, and
sets `nvqs = 1 + num_request_queues`. There is no notification virtqueue and no
`VIRTIO_FS_F_NOTIFICATION` feature bit anywhere in the tree. The device has no
channel for the backend to push an unsolicited message to the guest.

Consequences, in order of importance:

1. **Push-based live rollback is unavailable on the virtio-fs path.** AgentVFS
   cannot tell a running guest "inode 42 changed underneath you."
2. **What remains is pull-based and timeout-bound.** With `cache=auto` the guest
   revalidates after attribute/entry timeouts expire; with `cache=always` it may
   never revalidate. So live rollback becomes "eventually visible, bounded by the
   timeout" — not "atomically visible."
3. **Already-mapped pages are the hard case.** A rolled-back executable that the
   guest has mmap'd stays mapped from stale page cache regardless of timeouts.

This reframes Phase 0 Q2 and Phase 5. The remaining empirical question is not
"does invalidation work" — the mechanism is absent. It is: **with zero timeouts
under `cache=auto`, is the resulting staleness window small enough, and are
mapped pages handled safely enough, for a useful live-rollback claim?** If not,
the honest claim is rollback across a guest remount or restart, and the guest-side
cooperative agent (Phase 7) becomes load-bearing rather than optional — it can
drop caches and re-exec from inside the guest, which the host cannot force from
outside.

Escape hatches, in increasing cost: zero timeouts plus fsync/drop-caches from a
guest agent; guest remount of the virtio-fs mount; adding a notification queue to
QEMU and the guest driver (upstream work, kills "boot a stock image"); or Track B,
where block-device semantics sidestep FUSE caching entirely.

The remaining unknown is not capability but **content**: what exactly must be
serialized (inode table, handle table, dirty `WorkingTree` delta, in-flight
requests) and whether QEMU's internal-migration-only path
(`vuf_is_internal_migration` hardcoded `true`) covers the fork use case.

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

QEMU supports vhost-user-fs migration and the pinned crates expose device-state
transfer; nydusd simply does not implement the two trait methods. The decision
point is therefore no longer "is the protocol reachable" but "which snapshot
mechanism, and at what semantic cost."

### Track A — virtio-fs, semantics-first

AgentVFS as the writable `FileSystem` in nydusd. File-granular branch,
checkpoint, and rollback — visible to a running guest only within the limits set
by FUSE cache timeouts, since virtio-fs has no notification queue (see above).

Snapshot means overriding `set_device_state_fd` and `check_device_state` on the
nydusd backend and adding `DEVICE_STATE` to its advertised `protocol_features`:
serialize inode table, open handles, branch id, and dirty state; restore on the
far side. `fuse-backend-rs`'s `persist` feature and `Vfs::save_to_bytes` are a
starting point. The trait requires transfer I/O to happen off the request path.

Keeps: file granularity, timeout-bounded guest-visible rollback, CAS dedup at file
level.
Risks: state *content* is undefined (which structures, and how in-flight requests
are drained); QEMU exercises only the internal-migration path; **no push
invalidation exists on this transport**, so rollback visibility is bounded by
cache timeouts and mapped pages stay stale. The protocol plumbing itself is no
longer a risk.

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

These are not sequential phases, and **neither track is allowed to drop sandbox
fork.** Fork is the value claim; it is the one requirement both tracks must
satisfy. What the gate decides is which *cost* you pay to get it:

| | Track A | Track B |
|---|---|---|
| Sandbox fork (memory + fs) | required | required |
| File-granular fs branch | yes | no — block-level |
| Guest-visible live rollback | yes, if Gate 5 passes | no — swap the device |
| Snapshot mechanism | implement 2 defaulted trait methods | works today |
| Firecracker | needs a new virtio device | near-free |

Write down, before starting, which cost is acceptable. Phase 0 and Phase 5 supply
the evidence. Q3's answer tilts the gate toward Track A: its snapshot cost dropped
from unproven protocol work to implementing a documented trait. If Track A's
device-state work nonetheless proves infeasible, Track B still
delivers sandbox fork with weaker filesystem semantics — that is a real fallback,
not a failure. If *neither* track forks a sandbox, the project has failed its
central claim (see Failure Conditions).

### Atomicity applies to both

Both tracks face the same hard requirement, independent of transport: the memory
image and the filesystem checkpoint must name **one instant**.

Two ways this breaks:

- **Torn tree.** A checkpoint taken mid-write captures guest page cache the
  backend has never seen. The tree is internally inconsistent.
- **Skewed pair.** Memory captured at *t*, filesystem at *t'*. Each half is
  internally consistent; together they describe a machine that never existed —
  processes holding file descriptors to content that has moved.

The second is worse because it looks like success. A child boots, runs, and
produces wrong results later.

Mitigation is the cooperative boundary AgentVFS already has:
`agentvfs_runtime_boundary()` marks points where no write is in flight, so quiesce
→ capture both halves → resume is well defined. This makes the durability contract
of Phase 4 a prerequisite for Phase 6 rather than an independent concern.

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
   This is the live-rollback question, and it gates Track A. **The mechanism half
   is already answered, negatively** — see below. What remains is measuring what
   the guest actually does under `cache=auto` timeouts and `cache=always`.
3. ~~**Can the backend implement device state?**~~ **Answered** — yes, with no
   dependency patch. `vhost-user-backend 0.21.0` exposes
   `set_device_state_fd`/`check_device_state` as defaulted trait methods; see
   "The pinned crates already expose device state" above. Residual work is
   deciding *what* to serialize, which Phase 6 owns.

Deliverable: a written answer to each remaining question, and a Track A/B
recommendation.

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

**This phase resolves Phase 0's question 2 definitively.** Since push invalidation
does not exist on virtio-fs, the deliverable is a *measured staleness envelope*,
not a yes/no: with zero attribute and entry timeouts, how long after a host
rollback does the guest observe the new tree, for cold files, cached files, open
handles, and mmap'd executables. If that envelope is too wide to be useful,
record the degraded claim ("rollback across remount or restart"), promote the
Phase 7 guest agent to a requirement, and re-evaluate the value proposition
before continuing.

### Phase 6 — Sandbox fork (the deliverable)

Decide the track using Phase 0 and Phase 5 evidence, then implement its snapshot
mechanism:

- **A:** override `set_device_state_fd` / `check_device_state` on the nydusd
  backend and advertise `DEVICE_STATE`; serialize inode table, handles, branch,
  dirty state off the request path; test QEMU snapshot/restore and
  migrate-to-file.
- **B:** materialize branch state through `block_device` or `block_uffd`;
  present as virtio-blk; test VMM snapshot and fork.

Then build fork on top, which is the part neither Nydus nor any VMM provides:

1. **Quiesce** the guest at a cooperative boundary
   (`agentvfs_runtime_boundary()`), so no write is in flight.
2. **Capture atomically** — VMM memory snapshot and AgentVFS tree checkpoint must
   name the same instant. Record the pairing (memory image ↔ tree ref) as one
   unit; a child that resumes memory from *t* and filesystem from *t'* is a
   correctness bug, not a performance one.
3. **Resume the parent**, verifying it survives capture. Adopt AgentENV's
   terminal-vs-recoverable error distinction: a capture that mutated the runtime
   before failing means the parent is no longer safely runnable
   (`SandboxCaptureError::Terminal`).
4. **Fan out *N* children** concurrently, each branching the tree by reference and
   restoring the shared memory image. Children start independently; one failing
   must not affect its siblings.
5. **Diverge copy-on-write** — memory via the VMM's snapshot backing, filesystem
   via AgentVFS branches.

Interface shape follows `SandboxBackend` (`AgentENV/src/sandbox/backend.rs:214`):
`pause` → `snapshot` → `fork`, with per-child results.

Deliverable: *N*-way fork of a running sandbox with fork latency, per-child
resume-to-first-useful-work, and physical bytes for *N* children versus *N*
independent sandboxes. Plus a correctness test that a forked child observes a
filesystem consistent with its resumed memory — a file written immediately before
the fork boundary must be visible to every child exactly as the parent left it.

### Phase 7 — Performance gate

Controls, each answering a distinct question:

- native ext4 + virtio-blk — native block/filesystem baseline;
- stock nydusd virtiofs (RAFS read-only, no AgentVFS) — the cost of our layer;
- upstream `virtiofsd` over a host directory — virtio-fs transport baseline.

Measure, primary first:

- **fork latency for the Nth child** of a running sandbox, and its bytes;
- **physical bytes for N forked sandboxes versus N independent ones** — the dedup
  claim;
- **resume-to-first-useful-work for a forked child versus a cold boot** — the
  memory-reuse claim;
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

- **Gate 0 — Spike.** Guest boots on stock vendored nydusd; staleness envelope
  measured and written down. (Device-state: answered — the pinned crates expose
  it. Push invalidation: answered — virtio-fs has no notification queue, so the
  remaining question is quantitative, not existential.)
- **Gate 1 — Conformance.** Rust and C++ cores agree on root hashes.
- **Gate 2 — Read path.** Guest reads a RAFS base through the AgentVFS layer;
  lookup, attributes, traversal, symlinks, executables, repeated opens correct.
- **Gate 3 — Boot.** Minimal guest boots and runs a command from the layer.
- **Gate 4 — Mutation and durability.** Writes, renames, checkpoints, restart,
  and crash behaviour match the declared contract.
- **Gate 5 — Live rollback.** Host-initiated rollback is visible and safe to a
  running guest, or the degraded claim is recorded.
- **Gate 6 — Sandbox fork.** *N*-way fork of a running sandbox works on the chosen
  track: children resume from the parent's memory image, share its filesystem by
  reference, and observe filesystem state consistent with that memory image. This
  is the gate the project exists to pass.
- **Gate 7 — Performance.** Fork/rollback/dedup metrics justify the layer; latency
  within the stated budget.

## Failure Conditions

Declared in advance:

**Fatal — the central claim fails:**

- neither track produces a working sandbox fork (memory + filesystem);
- fork cannot be made atomic: children observe torn filesystem state relative to
  the memory image they resumed from, and no quiescence protocol fixes it;
- fork cost scales with rootfs size rather than with divergence, erasing the
  reason to branch at all.

**Serious — the claim narrows:**

- the inode/handle model cannot maintain correctness under FORGET and rename;
- guest boot requires filesystem semantics the extended format cannot express;
- live rollback is unachievable **and** rollback-across-restart is judged too weak
  to justify the work;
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
spike (boot / staleness envelope)
  -> vendor nydus
  -> agentvfs crate: core port + format extension
  -> impl FileSystem: inode table, resolution order
  -> boot + mutate + durability contract
  -> control plane + live rollback        <-- file granularity stands or falls
  -> SANDBOX FORK (memory + filesystem)   <-- the deliverable
  -> performance gate
  -> dragonfly (config)
  -> optional: firecracker / kata / DAX / fscache
```

## References

Verified in-tree:

- [QEMU vhost-user-fs device + migration](../thirdparty/qemu/hw/virtio/vhost-user-fs.c)
- [QEMU vhost-user device-state protocol](../thirdparty/qemu/hw/virtio/vhost-user.c)
- [Nydus virtiofs backend](../thirdparty/nydus/src/bin/nydusd/virtiofs.rs)
- Crate sources read at pinned versions from `thirdparty/nydus/Cargo.lock`:
  `vhost 0.15.0` (`src/vhost_user/message.rs`), `vhost-user-backend 0.21.0`
  (`src/backend.rs`, `src/handler.rs`) — not vendored in-tree; fetched from
  crates.io for inspection.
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
