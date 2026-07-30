# AgentVFS Phase 3: `impl FileSystem for AgentVfs`

- Status: proposed
- Date: 2026-07-29
- Implements: `docs/explore.md` revision 3, Phase 3 and Gate 2
- Builds on: `2026-07-28-agentvfs-rust-core-design.md` (Phase 1+2),
  `2026-07-29-agentvfs-single-file-cas-design.md` (Phase 2.5)

## Context

Phases 0–2.5 delivered: the transport spike (guest boots on stock nydusd,
host mutation visible in ~2 s), the vendored nydus library stack, the Rust CAS
core with format v2, and the pack storage engine. What does not exist is the
filesystem itself: nothing maps guest FUSE requests onto the three-level
resolution order (WorkingTree delta → WorkingTree base → RafsSuper), and no
daemon serves it.

Phase 3 builds that. It is the phase with the most new semantics and the
flagged top risk (the inode table); this spec pins the semantics before code.
Read path first, then mutation; Gate 2 is the read path end-to-end in a guest.

## Goals

1. `AgentVfs`, a `fuse_backend_rs::api::filesystem::FileSystem`
   implementation over `RafsSuper` + `BlobDevice` + `ObjectStore` (pack) +
   `WorkingTree`, unit-testable without mounting anything.
2. An inode table with nodeid + generation + FORGET refcounting, correct
   under rename/unlink of open nodeids and `readdirplus` reference handout.
3. Mutation: copy-up, write, create, unlink, mkdir, rmdir, rename, setattr,
   symlink, link, mknod, xattrs — against the format-v2 WorkingTree.
4. One daemon: the vendored `nydusd` gains `FsBackendType::AgentVfs`; no new
   binary.
5. Gate 2: a QEMU guest mounts a RAFS base through the layer and reads it
   correctly.

## Non-Goals

- Live rollback / branch verbs / control socket (Phase 5). The inode table
  only *provides* the generation machinery Phase 5 consumes.
- Durability contract and writeback cache (Phase 4). `WRITEBACK_CACHE` is not
  advertised in this phase; the fsync/flush semantics here are provisional.
- Chunk-addressed copy-up (Phase 8). Copy-up is whole-file, matching the
  whole-file blob model.
- DAX, fscache, EROFS export (Phase 9). Multi-branch-per-process, session
  tokens (roadmap L1.2, later).
- Performance work beyond not-advertising options we cannot honor. Phase 7
  measures; this phase is correctness.

## Verified API facts (checked 2026-07-29)

- `fuse_backend_rs::api::filesystem::Entry { inode, generation, attr: stat64,
  attr_flags, attr_timeout: Duration, entry_timeout: Duration }`. `inode = 0`
  in a lookup reply is a kernel-cacheable negative entry; `ENOENT` is also
  negative but uncached. Generation contract: an inode/generation pair must be
  unique for the filesystem's lifetime — satisfied trivially by never reusing
  nodeids (below).
- `Context { uid, gid, pid }`. `FileSystem` methods take `&self`; the
  vhost-user backend runs multiple worker threads → interior mutability only.
- `RafsSuper::load_from_file(bootstrap, ConfigV2, false)` → `create_blob_device`
  → `get_inode`/`ino_from_path`/`walk_directory(ino, parent, cb)` →
  `alloc_bio_vecs(device, off, size, user_io=true)` → `BlobDevice::read_to`
  (proven end-to-end by `tests/rafs_smoke.rs`).
- `ConfigV2` has **no** `deny_unknown_fields`; an `"agentvfs"` side key in the
  same JSON document parses independently.
- Vendored `nydus-service` exports everything the nydusd bin needs:
  `FsBackendCollection/MountCmd`, `create_vfs_backend`, `create_daemon`,
  `DaemonController`, `FsCacheHandler`.
- `WorkingTree` (Rust) already provides: `lookup`/`upsert`/`remove`,
  `rename_entry(_with_store)`/`rename_dir`, `for_each(_including_deleted)`,
  `set_base`, `update_link_group`, `link_count`, tombstone semantics.
- nydusd's `virtiofs.rs` composition: `Arc<Vfs>` → `Server<Arc<Vfs>>` →
  `VhostUserFsBackendHandler: VhostUserBackendMut` → `VhostUserDaemon`.

## The composition (one daemon)

```
guest ──virtio-fs──▶ nydusd (vendored bin)
                       └─ fs_backend_factory
                            └─ FsBackendType::AgentVfs  ← new, marked blocks
                                 └─ AgentVfs (agentvfs crate)
                                      ├─ ObjectStore (pack backend)
                                      ├─ WorkingTree (branch head → base map)
                                      └─ RafsSuper + BlobDevice
```

Vendoring additions, all in marked blocks per the vendoring policy:

1. `src/vendor/nydus/nydusd/` — copy of upstream `src/bin/nydusd/`
   (`main.rs`, `virtiofs.rs`, `api_server_glue.rs`) as a standalone workspace
   package depending on the vendored `nydus-service`/`nydus-api`/
   `nydus-storage`/`nydus-utils`. Features: `virtiofs`. Backends trimmed to
   `localfs` + `localdisk` (smaller surface; `http-proxy` returns with
   Dragonfly in Phase 8). `#![deny(warnings)]` may be relaxed to `warn` in a
   marked block if the vendored code trips newer-rustc warnings. Provenance
   recorded in `src/vendor/nydus/README.md` and `nydus-files.txt`.
2. `service/src/lib.rs` — `FsBackendType::AgentVfs` (+ `FromStr`/`Display`).
3. `service/src/fs_service.rs` — factory branch (below); `nydus-service`
   gains a path dependency on the `agentvfs` crate. Direction is
   `nydus-service → agentvfs → {nydus-rafs, nydus-storage, nydus-api}` — no
   cycle.

### Mount configuration

`FsBackendMountCmd.source` is the RAFS bootstrap path (same as `Rafs`).
`cmd.config` is parsed twice from the same JSON:

```json
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "..." } },
  "cache":   { "type": "blobcache", "filecache": { "work_dir": "..." } },
  "rafs":    { "mode": "direct", "enable_xattr": true },
  "agentvfs": {
    "store": "/path/to/pack-store",
    "branch": "main",
    "entry_timeout_secs": 1.0,
    "attr_timeout_secs": 1.0
  }
}
```

`ConfigV2` ignores the `"agentvfs"` key; `AgentVfsMountConfig` (serde, in the
agentvfs crate) reads only it. Defaults: `branch = "main"`, both timeouts
1.0 s. Timeout rationale: the Phase 0 spike measured ~2 s visibility under
the 5 s PassthroughFs defaults; 1 s tightens the staleness envelope while the
zero-timeout throughput cost is unmeasured (Phase 5 owns that trade; both
values must be *set explicitly*, never inherited — revision-3 decision).

### Store and tree at mount

Open the pack `ObjectStore` at `agentvfs.store`; read ref `branch` → root
tree hash → `rebuild_working_tree` → `WorkingTree::set_base`. Missing ref =
empty tree over the RAFS base (first boot). Commits (serialize tree, write
objects, advance the ref) are Phase 5's control verbs; this phase writes only
through the WorkingTree.

## The inode table

The one genuinely hard component. Everything else in this phase is plumbing.

### Node identity and nodeids

- Nodeids are u64, allocated from a monotonic counter starting at 2;
  `FUSE_ROOT_ID = 1` is the mount root. **Nodeids are never reused in v1** —
  evicted entries retire their nodeid. u64 does not wrap in practice; on
  exhaustion the backend returns `EMFILE` rather than wrapping (a leak would
  surface as gradual memory growth first, which the forget-stress test
  catches).
- **Identity key** (the reverse map, one node per *file*, not per *path*):
  - base-backed node → `Base(rafs_ino)` — RAFS hardlinks share one ino, so
    image hardlinks alias to one node, and copy-up (which flips `backing`)
    is instantly visible through every alias;
  - overlay node in a link group → `OverlayGroup(link_group_id)`;
  - other overlay nodes → `Overlay(path)`.
- On the first `link()` of a plain overlay file the node is re-keyed to its
  new group (reverse map updated, nodeid unchanged).

### Node state

```rust
struct Node {
    id: u64,                    // nodeid
    key: NodeKey,               // identity, above
    path: Vec<u8>,              // current path from mount root (WT convention)
    backing: Backing,           // Base(rafs_ino) | Overlay  (flips on copy-up)
    nlookup: u64,               // kernel lookup refs (lookup, readdirplus, create...)
    generation: u64,            // starts 1; bumped per the rules below
    open_handles: u32,          // for deleted-but-open and forget-while-open
    deleted: bool,              // unlinked while still open/looked-up
}
```

`InodeTable` = `HashMap<u64, Node>` + `HashMap<NodeKey, u64>` under one
`Mutex` (all table ops are short; contention is not a Phase 3 concern).

### Refcount discipline

- `lookup` positive → nlookup += 1 (get-or-allocate the node).
- `lookup` negative → `ENOENT` (uncached; see negative-entry decision).
- `create`/`mkdir`/`symlink`/`mknod`/`link` → the reply carries a node with
  nlookup = 1.
- `readdirplus` → each returned child gets nlookup += 1 (the kernel owes a
  forget per entry). Plain `readdir` takes **no** refs; dirent nodeids are
  informational.
- `forget(ino, n)` → nlookup −= n (saturating; a mismatch is logged, never a
  panic — guest-controlled). `batch_forget` iterates.
- Eviction only when `nlookup == 0 && open_handles == 0`. A forget that lands
  while handles are open leaves a zombie node; `release` of the last handle
  re-checks eviction. Deleted-but-open nodes stay resolvable until both
  counts reach zero.

### Generation rules

`generation` starts at 1 and is returned in every `Entry`. Bumped on:

- content change: staged-write flush, truncate, `create` over an existing
  node (O_TRUNC);
- attribute change: `setattr`, xattr set/remove, killpriv clearing;
- link-count change on the group (link/unlink bumps all nodes in the group);
- **rollback/branch operations (Phase 5)**: the table exposes
  `bump_generations(pred)`; Phase 5 bumps every node whose content or attrs
  changed between tree revisions. Revision 3's atomic-invalidation mechanism
  is exactly this bump plus the explicit timeouts — defined here, consumed
  there.

Rename does **not** bump (identity and content unchanged; name-cache
invalidation is the entry cache's job, bounded by `entry_timeout`).

## Resolution and the read path

### lookup(parent, name)

1. `path = node(parent).path + "/" + name` (bytes; no UTF-8 assumption).
2. WorkingTree delta: tombstone → `ENOENT`; live entry → overlay node.
3. WorkingTree base map: live entry → overlay node (deleted-in-base cannot
   recur — the base map is the committed tree).
4. RafsSuper `ino_from_path(path)`: found → base node (`backing =
   Base(rafs_ino)`); else `ENOENT`.

Steps 2–3 are the existing `WorkingTree::lookup` fall-through; step 4 is the
extension of the terminal case to `RafsSuper` the Phase 1+2 spec anticipated.
An overlay entry shadows the base entry of the same path by construction.

### getattr

Overlay node → attrs from the WT entry (mode/uid/gid/size/mtime/nlink via
`link_count`, rdev for special kinds). Base node → `stat64` from the RAFS
inode (`get_extended_inode().get_attr()`), nlink from the image.

### readdir / readdirplus / opendir / releasedir

`opendir` builds the merged child list **once** into the dir handle:

- RAFS children via `walk_directory(rafs_ino)`;
- WT children directly under the dir (delta additions/modifications minus
  tombstones; WT base-map entries under the dir);
- overlay shadows base by name; tombstones hide base children.

Cookies are indices into this snapshot. `readdir` serves slices; dirent
nodeids come from get-or-allocate **without** taking refs. `readdirplus`
performs a full lookup per child (refs taken, `Entry` with generation and
timeouts). A snapshot that outlives a mutation serves stale directory
contents — standard FUSE directory semantics, bounded by entry revalidation
on the next `opendir`.

### read (base)

The `rafs_smoke.rs` recipe: `inode.alloc_bio_vecs(&device, offset, size,
user_io=true)` → `device.read_to(writer, bio)` for each vec, where `writer`
is the guest-memory `ZeroCopyWriter` handed to `FileSystem::read`. `user_io =
true` is mandatory (the blob cache short-circuits internal IO).

### read (overlay)

`store.open_blob(hash)` → pread at `payload_offset + offset` →
`ZeroCopyWriter::write`. Whole-file blobs; no chunking this phase.

## Mutation semantics

### Copy-up

Triggers: `open` with any write flag on a base node; `setattr`/xattr write on
a base node; `link()`/`rename` involving a base node. Copy-up reads the full
base content through `BlobDevice`, `write_blob`s it into the CAS, and upserts
a WT entry (mode/uid/gid/xattrs from the RAFS inode, link group **not**
inherited — image hardlink identity ends at copy-up; documented narrowing).
The node's `backing` flips in place; nodeid and lookup state are preserved,
and all aliases see the flip (identity keyed by rafs_ino, above). Copy-up is
O(file size) — accepted, Phase 8's chunk addressing makes it by-reference.

### write / flush / fsync / release

- First write on a handle stages the whole current content in memory
  (base via BlobDevice, overlay via `read_blob`); later writes patch the
  staged buffer (extending as needed). Memory bound: file size per dirty
  handle — fine for Phase 4's workload ladder; large/sparse files are a
  documented v1 limit.
- `flush` and `fsync` persist: `write_blob(staged)` → upsert WT entry (new
  hash, size, mtime) → generation bump. Idempotent when clean.
- `release` persists if dirty, decrements `open_handles`, re-checks eviction.
- Concurrent writers to one file: last flush wins (whole-file model);
  documented, not a Phase 3 correctness target.

### create / unlink / mkdir / rmdir

- `create`: WT upsert (empty blob hash); reply node nlookup = 1, handle
  opened in the staged-dirty state.
- `unlink`: WT tombstone; link-group count decrement; node marked `deleted`;
  content stays readable through open handles until both counts drain.
- `mkdir`: WT upsert (dir kind, mode). `rmdir`: emptiness is evaluated over
  the **merged** view (a dir containing only base children shadowed by
  nothing is not empty; one whose children are all tombstoned is), then
  tombstone.

### rename

Same-tree only (one mount, no cross-device). File: `rename_entry_with_store`
(copy-up first if base-backed); the destination's occupant (base or overlay)
gets tombstoned. Directory: `rename_dir` rewrites the WT subtree prefix; base
children under the old prefix are hidden by a directory tombstone + recreated
overlay entries only where shadows exist — the base subtree remains
addressable under the new prefix through the resolution order because RAFS
lookup is by full path... it is not: RAFS paths are fixed. **Directory rename
over a base-populated subtree therefore copies the affected WT shadow set and
tombstones the old prefix; unshadowed base children under a renamed base
directory stay reachable only if the target base dir is also renamed** — i.e.
rename of a pure-base directory makes its base children disappear under both
names unless materialized. v1 rule: renaming a directory materializes
(copies up) its *direct* WT-shadowed children and records the base→base
mapping as an overlay dir entry whose `backing` stays `Base` for children —
implemented as: the renamed overlay dir carries `base_prefix: old_path`, and
resolution under it tries `RafsSuper` at `base_prefix + rest` before ENOENT.
This keeps rename O(shadow set), not O(subtree). (Stress-test this; it is
the subtlest rule in this spec.)

### setattr / xattrs / killpriv

`setattr` (mode/uid/gid/size/mtime): copy-up if base; size changes re-stage
content (truncate = zero-fill extension or blob rewrite). Xattrs on overlay
nodes live in the v2 attrs block; base xattrs are read-only until copy-up
(`getxattr`/`listxattr` fall through to the RAFS inode). `HANDLE_KILLPRIV` is
advertised and implemented: any write/truncate to a file with suid/sgid bits
or a `security.capability` xattr clears them in the WT attrs.

### link / symlink / mknod

`link`: copy-up if base; `update_link_group`; nlink from `link_count`.
`symlink`/`mknod`: WT upserts of the v2 kinds (symlink target, fifo/socket/
device with rdev) — pure metadata, no host syscalls. `readlink` from the WT
entry or the RAFS inode.

### statfs

`statvfs` of the store root (pack layout); faked only where statvfs is
meaningless (namemax 255).

## Options, errors, threads

`init` advertises: `ASYNC_READ | PARALLEL_DIROPS | BIG_WRITES |
ATOMIC_O_TRUNC | HANDLE_KILLPRIV | CACHE_SYMLINKS`. Explicitly not:
`WRITEBACK_CACHE` (Phase 4's contract), `ZERO_MESSAGE_OPEN/OPENDIR`
(optimization), `EXPORT_SUPPORT` (no NFS export), `ATOMIC_O_TRUNC` is safe
because our open already handles trunc. Unimplemented verbs return `ENOSYS`
(fallocate, lock, bmap, ioctl, poll, copy_file_range, lseek).

Error mapping: `CasError::Missing` → `ENOENT`; name-too-long → `ENAMETOOLONG`;
not-a-dir / is-a-dir → `ENOTDIR`/`EISDIR`; non-empty rmdir → `ENOTEMPTY`;
cross-namespace weirdness → `EIO` with a log line. **No panic on
guest-controlled bytes** — every deserialize/parse path returns an errno; the
fuzz targets from Phase 2 already cover the deserializers.

Threading: `&self` everywhere; `RwLock<WorkingTree>`, `Mutex<InodeTable>`,
`Mutex<HandleTable>`; `ObjectStore`, `RafsSuper`, `BlobDevice` are already
`Sync` (nydus serves them from worker threads). Lock order (never inverted):
`InodeTable` → `WorkingTree` → `ObjectStore`.

## Testing

Unit/integration without mounting (the `FileSystem` trait is directly
callable):

- fixture: tempdir source tree (nested dirs, file, hardlink pair, symlink,
  fifo, `user.*` xattrs) packed by `nydus-image` (the `rafs_smoke` pattern),
  pack store in a tempdir;
- read path: lookup/getattr/read/readdir/readdirplus against known content;
  base hardlink aliasing (one nodeid, nlink = 2); negative lookups;
- mutation: create/write/read-back, copy-up correctness (write a base file,
  read through the same and a fresh lookup), unlink + ENOENT,
  deleted-but-open reads, mkdir/rmdir (incl. shadowed-emptiness), rename of
  files and base-populated dirs (the prefix rule above), setattr, xattr
  round-trip, killpriv clearing, link/unlink group semantics;
- forget-stress: random lookup/forget/readdirplus sequences asserting
  nlookup never underflows, the table drains to empty, and nodeids are never
  reused;
- model proptest: random op sequences against an in-memory model
  (content = last write, lookup-after-create, ENOENT-after-unlink, readdir
  set-equality over the merged view).

Gate 2 (guest end-to-end), `scripts/gate2-readpath.sh` modeled on
`scripts/spike/gate0-virtiofs.sh` (same kernel-from-deb, busybox initramfs,
`vhost-user-fs-pci` pattern; reuses the gate0 ubuntu:24.04 RAFS fixture with
hardlink/fifo/socket/symlink probes):

- boot on the vendored nydusd with the AgentVfs backend; guest checks:
  `MOUNT_OK`; full-tree listing matches the source fixture; `links=2` on the
  hardlink pair; symlink resolution; `prw-`/`srwx` types; loader exec test;
  sha256 of a file equals the host original; `user.*` xattr read;
- mutation smoke: guest creates/writes a file, re-reads it, host-side asserts
  the WorkingTree picked it up (`WRITE_SMOKE_OK`);
- prints `GATE2_PASS` / `GATE2_FAIL` per check.

## Deliverables

1. `src/agentvfs/src/vfs.rs` + `inode_table.rs` (+ `handle_table` inline):
   `AgentVfs`, the `FileSystem` impl, config types.
2. Vendored: `src/vendor/nydus/nydusd/`, `FsBackendType::AgentVfs`, factory
   branch — marked blocks, provenance updated.
3. `src/agentvfs/tests/vfs.rs` (unit + model proptest + forget-stress).
4. `scripts/gate2-readpath.sh` and a recorded `GATE2_PASS` run.
5. `docs/explore.md`: Gate 2 stamped; Phase 3 status noted.

## Exit criteria

- `cargo test -p agentvfs` and `cargo build --workspace` green;
- Gate 2 guest run passes every check;
- forget-stress shows a drained table and no reuse;
- no `unwrap`/`panic` path reachable from guest-controlled input (reviewed).

## Risks

1. **FORGET/refcount errors** — the phase's named top risk; mitigated by the
   never-reuse rule (kills the stale-nodeid class), the zombie-node rule,
   and the stress test.
2. **readdirplus ref leaks** — kernel owes a forget per plus entry; the
   stress test includes plus traffic.
3. **Base-dir rename prefix rule** — subtlest semantic; gets dedicated tests.
4. **Vendored-bin build friction** — feature graph and `deny(warnings)`;
   mitigated by trimming backends and allowing a marked relaxation.
5. **BlobDevice latency on worker threads** — sync trait + nydus cache
   workers is the stock nydusd model, so it is known-good, but boot-time
   latency is unmeasured until Phase 4.

## Open questions

1. Default timeouts (1.0 s chosen arbitrarily tight-ish): Phase 5's
   staleness-envelope measurement sets the shipped values, including the
   zero-timeout throughput cost.
2. Whether copy-up should preserve image hardlink identity as a link group
   (narrowing documented above): only if a Phase 4 workload shows it matters
   (dpkg/rpm hardlink games).
3. `no_open`/`no_opendir` (PassthroughFs uses them for writeback): revisit
   with the Phase 4 durability contract.

## Implementation notes (as-merged, 2026-07-29)

Deviations from this spec found during implementation (runs A/B), recorded
because later phases build on them:

1. **mtime, base_prefix, and opacity are carried as reserved xattrs in the v2
   attrs block** (`agentvfs.mtime` 12-byte LE, `agentvfs.base_prefix`,
   `agentvfs.opaque`). Format v2 has no mtime field, and the carriers above
   are unspecified here; reserved keys survive node eviction and commits
   without touching the frozen AVAT/AVT2 formats. They are filtered from
   `getxattr`/`listxattr`; guest `setxattr` on them → `EPERM`. **Phase 5 must
   preserve these keys across commit/rollback serialization.**
2. **`agentvfs.opaque` exists beyond this spec**: `mkdir` over a base-visible
   path must not merge image children (rmdir-then-mkdir correctness); the
   model proptest proved it necessary.
3. **Rename re-materializes whiteouts explicitly** — `WorkingTree::rename_dir`
   is RAFS-unaware and erases moved tombstones; `vfs.rs` collects them
   pre-move and re-upserts each where the image genuinely has the entry,
   resolved through the deepest `base_prefix` anchor. This spec's directory
   rule underspecified nested-prefix whiteout moves.
4. **Copy-up re-keys the node `Base(ino) → Overlay(path)`** (nodeid
   preserved), resolving this spec's internal contradiction between
   "identity keyed by rafs_ino" and "image hardlink identity ends at
   copy-up": already-looked-up aliases share one node and all see the flip;
   fresh lookups post-copy-up diverge, which is the documented narrowing.
5. `create()` handles start staged-**clean** (create already persists the
   empty blob); staged-dirty-on-open would wrongly trigger killpriv at
   release.
6. Base dir uid/gid/mtime/root-mode mirror nydus's exact rules (guest-visible
   parity with stock nydusd). `EFBIG` guard at 1 GiB on staged
   write/truncate — the "large/sparse v1 limit" made concrete.
7. `AgentVfs` also implements fuse-backend-rs 0.14's `BackendFileSystem`
   (`mount()` returns the pinned root entry) — required for `Vfs::mount`; a
   plain `FileSystem` impl is not mountable. Not anticipated above.
8. `init` advertises exactly the options listed here (no `DO_READDIRPLUS`;
   kernels then use plain readdir — revisit at Phase 7). `RENAME_NOREPLACE`
   honored, `RENAME_EXCHANGE` → `ENOSYS`; `batch_forget` iterates; `access`
   left at the trait default.
9. `WorkingTree`'s internal `Mutex` is used bare (no outer `RwLock`) — all
   locks are only ever held sequentially, so the lock order cannot invert.
10. Daemon side: `FsBackendType::AgentVfs` appended last (Versionize index
    stability); the factory does the `ConfigV2` + `AgentVfsConfigDoc`
    double-parse; `create_vfs_backend` runs the backend with
    `no_open=false, no_opendir=false, killpriv_v2=true`; a `--bootstrap`
    config carrying the `"agentvfs"` key selects the backend (no new CLI
    flag). Vendored `nydusd` trims backends to localfs+localdisk and relaxes
    `deny(warnings)` → `warn`, both in marked blocks.
