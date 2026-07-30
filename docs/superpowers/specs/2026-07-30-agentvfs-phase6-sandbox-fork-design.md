# AgentVFS Phase 6: Sandbox Fork — Memory and Filesystem Together (Track A)

- Status: implemented (as-merged 2026-07-30; Gate 6 PASSED)
- Date: 2026-07-30
- Implements: `docs/explore.md` revision 3, Phase 6 and Gate 6 — the
  deliverable the project exists to pass
- Builds on: Phase 5 spec + implementation notes (as-merged), the Phase 4
  durability contract, Phase 3's inode table, Phase 2.5's pack engine

## Context

Every prior phase is complete (Gates 0–5 PASSED). The layer boots, mutates,
is durable, checkpoints, rolls back live, and branches — all over the
daemon's API socket. Phase 6 is the payoff: **fork a running sandbox —
memory and filesystem together — in milliseconds and near-zero bytes**, with
*N* children resuming from the parent's exact memory image and sharing its
filesystem by reference, diverging copy-on-write.

Track decision, made per the explore.md gate ("write down, before starting,
which cost is acceptable"): **Track A** — virtio-fs with backend device
state — because Phase 0 Q3 reduced its snapshot cost to two defaulted trait
methods, Gate 5 proved the file-granular semantics it keeps, and the
exploration below shows the mechanism is fully specified on the stock
stack. Track B (block device) remains the sanctioned fallback if device
state proves infeasible; it delivers fork with weaker filesystem semantics.

## Verified facts (checked 2026-07-30)

### QEMU and the vhost-user device-state protocol

- **System QEMU 8.2.2 is sufficient — no QEMU 11.0 build needed.** The
  interface commits (`cda83adc62` vhost-user migration state transfer,
  `bca3e2a138` vhost-user-fs internal migration, both 2023-10-16) are
  tagged in **v8.2.0**. This corrects explore.md Phase 0's "QEMU 11.0 is
  only required for Phase 6 device state" — the gates keep the system QEMU.
- `savevm` is unusable for the gates' diskless `-kernel/-initrd` VMs (no
  block device to hold vmstate); **migrate-to-file is the path**:
  QMP `stop` → `migrate "file:/snap/parent.vmstate"` → poll
  `query-migrate` → `cont`. Restore: fresh QEMU with `-incoming "file:…"`
  plus **identical** `-kernel/-initrd/-append/-m/-smp/-cpu`/device list
  (those are host-side machine config, not migrated). Parent stopped before
  migrate ⇒ children restore into the paused runstate; `-S` is cheap
  belt-and-braces.
- `vuf_is_internal_migration` is hardcoded `true`, so migrate-to-file
  carries the backend's state blob **inside the single snapshot stream**.
  The memory↔filesystem pairing is thereby structural: one artifact names
  one instant (explore.md, "Atomicity applies to both").
- Protocol (vhost crate 0.15.0, vhost-user-backend 0.21.0):
  `SET_DEVICE_STATE_FD{direction: SAVE|LOAD, phase: STOPPED}` (only phase
  that exists) carries one fd — a pipe end whose ownership passes to the
  backend. `VhostUserBackendMut::set_device_state_fd` / `check_device_state`
  are defaulted to Unsupported and forwarded by blanket impls through
  `Arc<RwLock<…>>` — the vendored daemon's exact wrapper
  (`S = Arc<RwLock<VhostUserFsBackendHandler>>`). **Transfer I/O must not
  happen on the request thread** (QEMU doesn't touch the pipe until the
  reply lands): spawn a transfer thread, return `Ok(None)`, report the
  outcome via `check_device_state`. The blob is opaque, EOF-terminated,
  unbounded; QEMU's ≤1 MiB chunk framing must not matter.
  `vuf_check_migration_support` fails the save unless the backend
  advertises `VhostUserProtocolFeatures::DEVICE_STATE` (`0x0008_0000`) —
  nydusd currently advertises only `MQ | BACKEND_REQ`
  (`virtiofs.rs:167-169`), which is why no snapshot is possible today.
- Drain point: QEMU stops the device and disables vrings before SAVE; the
  handler's inner `Mutex<VhostUserFsBackend>` is held across each
  `process_queue` batch, so taking it waits out in-flight FUSE ops.

### The minimal faithful AgentVfs state

Captured after quiesce → flush-all-dirty → `commit()` (at which point the
committed ref provably equals the WorkingTree's merged view — verified
2026-07-30: the serializer covers the merged view; attrs blocks and all
reserved markers ride in CAS; only the invisible base/delta split and
ingest-walk markers are lost):

1. `ControlState.branch` and the committed root hash (restore-time check).
2. **Inode table, verbatim** — every `Node` field: `id`, `key`, `path`,
   `rafs_path`, `backing`, `nlookup`, **`generation`**, `open_handles`,
   `deleted`, `deleted_entry`; plus `next` and `allocated` counters
   (`by_key` is rebuilt from non-deleted nodes). Generations are restored
   **verbatim — not bumped, not restarted.** Gate 5's measured finding is
   the evidence: a changed generation makes the kernel drop the inode
   incarnation wholesale and sever pinned fds with EIO. The tree is
   byte-identical at the boundary, so equal generations are *correct* —
   kernel revalidation sees no change and trusts its caches: zero-disruption
   fork.
3. **Handle table** — `next`; file handles `{node, writable, append, sync,
   fallback_blob}` with `staged`/`dirty` asserted clean by the pre-capture
   flush (a `Some(clean)` buffer equals tree content anyway); dir handles
   verbatim (the kernel holds readdir cookies that index them).
4. `mount_time` (keeps default atime/ctime/mtime byte-identical).

Explicitly not serialized: the WorkingTree (rebuilt from the ref), the
fuse-backend-rs `Vfs` superblock (single mount at "/" ⇒ deterministic
`fs_idx = 1` — a documented assumption of this composition), the store
pending set, the checkpoint thread (restarted from config).

### The pack store is single-writer — fork needs layered stores

Verified 2026-07-30: no file locking anywhere; open is always read+append
with unconditional recovery-truncate; the index/heads are an in-memory
snapshot at open with no refresh; cross-process appends silently corrupt
offsets and ref seqnos. N children writing one store is **unsafe**;
per-child pack copies destroy the near-zero-bytes claim. The topology:

- The **parent store opens read-only** (new open mode: no create, no
  append, no recovery-truncate) as each child's **lower layer**.
- Each child appends only to its **own pack** (single-writer respected).
- Safe because objects are immutable and content-addressed: no
  invalidation, ever; the child's index snapshot at open stays valid even
  while the resumed parent keeps appending (append-only ⇒ known offsets
  never move).
- Dedup consults the merged index: content the parent has is never
  re-appended to the child. **Physical bytes for N children = parent store
  + Σ per-child divergence** — the explore.md value claim, measurable at
  Gate 7.
- Recorded caveat: no `compact()` of the parent while children live
  (cross-layer GC/reference counting is future work).

### The memory half (honest accounting)

The snapshot file is a full copy of guest RAM; each restoring child gets
private pages. **No stock-QEMU COW/shared-memory fork mechanism exists**
(memfd `share=on` is about backend mmap access, not the stream;
`memory-backend-file,share=off` conflicts with vhost-user's shareability
requirement and `-incoming` rewrites every page anyway). N children = N
full RAM copies — recorded, reported in the gate, and the reason the
project's dedup claim is stated on the filesystem half. AgentENV-style
userspace memory layering (overlaybd memory images) is possible future
work, not Phase 6.

## The operations

### Capture (parent sandbox)

1. **Quiesce** — the guest reaches a cooperative boundary: no write in
   flight, everything flushed (`sync`). In the gate, the guest idles at a
   marker after `sync`; the explore.md `agentvfs_runtime_boundary()` hook
   is recorded as runtime integration work, not gate scope.
2. QMP `stop` — guest frozen at the boundary.
3. QMP `migrate file:` — QEMU streams RAM, then calls
   `SET_DEVICE_STATE_FD{SAVE, STOPPED}`. nydusd's transfer thread: backend
   mutex (drain) → AgentVfs control mutex → `flush_all_dirty()` (no-op at
   a true boundary; an error here means the boundary was violated) →
   `commit()` → `save_state()` → the pipe fd.
4. `check_device_state` reports the transfer outcome; `query-migrate`
   reaches `completed`. On failure: `cont` the parent and report
   (AgentENV's non-terminal capture error); a parent that cannot be
   resumed is `SandboxCaptureError::Terminal`.
5. QMP `cont` — **the parent resumes immediately after capture** and keeps
   writing to its own store (safe for children's frozen views, per above).

### Fork (children 1..N)

For each child *k*, concurrently (AgentENV: children start independently;
one failing must not affect siblings):

1. Start child nydusd *k* with config store = child pack dir *k* +
   `"parent_store": <the shared parent store, opened read-only>`. It
   mounts AgentVfs with an empty child pack (no ref → empty tree —
   harmless: the guest is still paused).
2. Start child QEMU *k* with identical machine config + its own chardev
   socket + `-incoming "file:/snap/parent.vmstate"` + `-S`.
3. During stream load, QEMU calls `SET_DEVICE_STATE_FD{LOAD, STOPPED}` →
   transfer thread reads the blob to EOF → `restore_state()`:
   `write_ref(branch, root)` in the child pack (the head names objects
   that resolve through the parent layer — **this is branching by
   reference**), rebuild the WorkingTree, install inode/handle tables
   verbatim, set branch + `mount_time`.
4. `check_device_state` OK → stream completes → QMP `cont` → the guest
   resumes at the exact instruction after the boundary, its kernel's
   dentries/fds/refcounts matching the restored tables exactly.
5. Per-child result collected; failures are isolated to that child.

All children use branch `main` — ref namespaces are per-pack, isolation is
structural. The snapshot file is the recorded (memory image ↔ tree ref)
pairing, shared read-only by all children.

### The state blob

`magic "AVFSST01"` || one JSON document (debuggable; nodes are ~thousands,
size is noise; framing-independent):

```json
{ "version": 1, "branch": "main", "root": "<hex>", "mount_time": <u64>,
  "table": { "next": <u64>, "allocated": <u64>,
             "nodes": [ {id, key, path, rafs_path, backing, nlookup,
                         generation, open_handles, deleted,
                         deleted_entry} … ] },
  "handles": { "next": <u64>,
               "files": [ {node, writable, append, sync, fallback_blob} … ],
               "dirs":  [ {node, entries: [{name, nodeid, type_}]} … ] } }
```

`NodeKey` (`Base(u64) | OverlayGroup(Hash) | Overlay(Vec<u8>)`), `Hash`
(hex), and paths (byte arrays) get serde impls in the crate. Restore
validates magic+version, checks `root` parses, then applies under the
control mutex.

### Layered store (crate work)

- `AgentVfsMountConfig` gains `"parent_store": "<path>"` (optional; absent
  = today's single-level behavior).
- `PackStore::open_read_only(path)`: no `create_dir_all`, no append open,
  no recovery-truncate; index/heads built from the meta.log prefix at open.
- `ObjectStore` gains `parent: Option<Arc<ObjectStore>>`. Reads (tree
  objects, blob payloads, `object_exists`, size lookups) consult the
  parent on miss. `BlobHandle` is backend-local (payload_offset): reads
  resolve through the layer that owns the object — **owned bytes at the
  layering boundary, no cross-layer handles.**
- Writes consult the merged index for dedup (parent hit ⇒ no child
  append) but append only to the child pack. Refs are child-local;
  `write_ref` names hashes from either layer. `list_refs` reports the
  child's. `compact()` refuses to run on a child with a parent (and the
  no-parent-compaction caveat is documented).

## Gate 6 — N-way fork of a running sandbox

`scripts/gate6-fork.sh`, self-contained per gate convention (kernel-from-deb,
busybox initramfs, workbench fixture reuse, embedded python3 QMP driver).
Parent guest: the Phase 3-style boot, a workload, then the boundary
sequence: write file F with known content, `sync`, hold an open fd on F,
keep F's expected bytes in a shell variable (the skew detector), echo the
boundary marker, idle. N=4 children at `-m 512`.

Checks (`GATE6_PASS`/`GATE6_FAIL` each):

1. **parent_snapshot** — migrate completes, snapshot file exists, parent
   `cont` resumes and continues its workload (capture is non-disruptive).
2. **children_resume** — all N children restore and reach their first
   post-resume marker.
3. **fork_fs_memory_consistency** — the gate's raison d'être: in every
   child, F read post-resume (via the held fd AND via fresh open) equals
   the parent's pre-fork bytes, and the child's in-RAM copy of the
   expected bytes agrees — one instant, no torn tree, no skewed pair.
   The parent's own post-resume read agrees too.
4. **branch_isolation** — each child writes divergent content at the same
   path; each reads only its own; parent unaffected; per-pack refs
   independent (host-side `store_dump`).
5. **resume_to_first_useful_work** — per-child restore→first-command time
   versus Gate 3's ~1.7 s cold boot (PASS if decisively lower; printed).
6. **fork_latency** — stop→all-N-resumed wall time and marginal per-child
   cost (printed for Gate 7; the Nth child's cost must not scale with
   rootfs size — the snapshot file, not the tree, dominates).
7. **physical_bytes** — du(parent store) + Σ du(child packs) after
   divergence versus N × du(one independent sandbox's store for the same
   workload): PASS on a stateable margin — the dedup claim.
8. **child_failure_isolation** — one child (QEMU+nydusd) killed
   post-resume; siblings and parent continue unaffected.

Printed metrics: snapshot file size, per-child RAM (recorded full-copy
limitation), envelope numbers. 3 consecutive PASS runs.

## Code deliverables

1. **Crate** (`src/agentvfs/`): serde impls (`Node`, `NodeKey`, `Hash`
   helpers, handle structs); `AgentVfs::{save_state, restore_state}`;
   `flush_all_dirty()`; InodeTable accessors (`next`/`allocated`
   get+set, restore constructor rebuilding `by_key`); HandleTable
   accessors; layered store (`PackStore::open_read_only`,
   `ObjectStore.parent`, two-level reads, merged dedup consult,
   `parent_store` config key).
2. **Crate tests** — new `src/agentvfs/tests/fork.rs`:
   state round-trip (nodeids/generations/refcounts/handles/mount_time
   byte-exact; commit-after-restore; forget accounting); layered store
   (parent-visible reads; child-private appends; cross-layer dedup;
   child-local refs; 2-children divergence from one checkpoint;
   parent-keeps-appending frozen-view safety); a full in-process
   save→N-restore fork simulation.
3. **Vendored nydusd** (marked blocks): advertise `DEVICE_STATE`; stash
   `Arc<Vfs>` in the backend handler; `set_device_state_fd` /
   `check_device_state` with the transfer thread; SAVE = control-lock →
   flush_all → commit → save_state → fd; LOAD = read-to-EOF →
   restore_state; reuse the Phase 5 downcast; README subsection; sync
   checker green.
4. **`scripts/gate6-fork.sh`** as above.

## Testing and exit criteria

- `cargo test -p agentvfs` green (existing 145 + new);
  `cargo clippy --workspace --locked -- -D warnings` clean;
  `check-nydus-sync.sh` green.
- `GATE6_PASS` on all 8 checks, 3 consecutive runs, with fork latency,
  resume-to-first-useful-work, and physical-bytes numbers recorded into
  explore.md.
- `scripts/gate5-rollback.sh` still passes (device-state code must not
  disturb the request path).
- **The atomicity claim is the reference**: if any child ever observes
  filesystem state inconsistent with its resumed memory, that is a code
  bug or an explicitly recorded claim amendment — decided, not tuned.

## Risks

1. **Transfer-thread plumbing** (pipe EOF, framing, check ordering) —
   failure mode is a failed migrate (parent `cont`s; recoverable), not
   corruption. The gate's full QEMU round-trip is the evidence.
2. **Restore fidelity** (a missed field → guest ESTALE/EIO storm) —
   byte-exact round-trip tests + the gate's fd-held-across-fork check.
3. **Layered read-path offset confusion** between packs — owned-bytes-at-
   the-boundary rule + dual-layer conformance tests against
   `cas-digest`-verified roots.
4. **RAM budget** — 5 × 512 MiB ≈ 2.5 GiB; `-m` is a script variable.
5. **Track A infeasibility** — Track B (block_uffd/block_device +
   virtio-blk) is explore.md's sanctioned fallback, not a failure.

## Open questions

1. Where the fork orchestrator lives long-term (a Rust `agentvfs-fork`
   host binary vs. the gate's script+QMP) — Phase 7's measurement needs
   decide; the interface shape is AgentENV's `SandboxBackend` either way.
2. Whether children should get generated branch names for operator
   visibility (all use `main` today; per-pack namespaces make it safe).
3. Cross-layer GC: reference counting from parent into child packs, or
   keep-the-parent-frozen-until-children-exit policy — future work, noted
   with the compact() caveat.
4. AgentENV-style memory layering (overlaybd memory images) to attack the
   N× RAM cost — future work; the FS half carries the dedup claim for now.

## Implementation notes (as-merged, 2026-07-30)

1. **The spec's verified facts missed the dirty-logging handshake (gate
   finding, fixed).** QEMU 8.2.2 refuses any migration of a vhost-user
   device unless the backend also negotiates dirty logging — independent of
   DEVICE_STATE: an init-time blocker without
   `VHOST_USER_PROTOCOL_F_LOG_SHMFD` (`hw/virtio/vhost-user.c:2240-2245`)
   and a second without `VHOST_F_LOG_ALL` (bit 26;
   `hw/virtio/vhost.c:1519-1524`), with `SET_LOG_BASE` behind them. The
   vendored daemon now advertises both and runs its guest memory as
   `GuestMemoryMmap<BitmapMmapRegion>` (vhost-user-backend 0.21.0 ships the
   type for exactly this; the previous `type Bitmap = ()` would panic in
   `replace()`). Found by the first gate run's QMP error — the spec's
   device-state reading covered only `vuf_check_migration_support`.
2. **Blob handles are id-keyed maps, not bare arrays** (deliberate
   deviation): the resumed kernel's held fds and readdir cookies name
   handle ids, so `files`/`dirs` serialize as `BTreeMap<handle_id, value>`.
3. **`InodeTable::install(&self, other)` + `mount_time: AtomicU64`**
   (deliberate deviation): `restore_state` takes `&self`, so the rebuilt
   table and mount time install through the existing mutexes/atomics
   rather than by assignment.
4. **The gate's cooperative boundary is a second serial port, not a
   sleep.** The guest blocks in `read GO < /dev/ttyS1` at the boundary;
   the host releases each instance only after *its own* `cont`. A sleep
   idle would race the stop and carry its leftover into every resume
   measurement. The GO line also delivers the fork index the divergence
   workload embeds (busybox `date` has no `%N`, and urandom/boot_id are
   RAM-resident — identical across fork children).
5. **`physical_bytes` check redesigned after failing as specified.** The
   original threshold (Σ child packs < parent) is arithmetically
   unsatisfiable when the shared base is small next to per-instance
   divergence (~21–24 KB/pack for 40 files incl. per-node attrs blocks).
   The gate now gives the pre-fork workload a real shared base
   (`bench.tar`, ~1,000 files) and asserts the spec's formula —
   `parent + Σ children` vs `N × (parent + max child)`, ≥2× saving —
   plus a structural guard (`10 × child < parent`) that catches any
   regression to per-child copies. Measured: **3.7× saving** (940,696 B
   vs 3,496,736 B, run 2 of 3); child packs ≈ 1/38 of the parent.
6. **Frozen-view dedup caveat observed, benign:** children dedup against
   their open-time index snapshot, so a handful of tiny attrs blocks the
   parent appended *after* a child's open were re-appended by that child
   (17 × 45 B). Content-addressed, harmless, exactly the documented
   frozen-view semantics.
7. **Measured (3 gate runs + 1 independent verification, 2026-07-30):**
   capture (parent stop → migrate completed) 927–945 ms; snapshot
   124.6–128.4 MB (full 512 MiB RAM + device-state blob — the honest
   no-COW accounting); fork latency (stop → last of 4 children verified)
   1713–1748 ms; per-child resume-to-first-useful-work 304–371 ms (Gate
   3's cold boot: ~1.7 s — **~5× faster**); child packs 19.9–23.9 KB
   against an 850 KB parent store. Gate 5 re-run after the device-state
   work: 12/12, no request-path regression. `store_dump` does not open
   the parent layer, so on a child pack only its ref line is
   host-readable (the gate asserts child state via the status API and
   store copies instead; a layered `store_dump` flag is tooling future
   work).
8. **Test counts:** 156 crate tests (11 new: 9 `tests/fork.rs` + 2 unit),
   925 workspace tests, api suite 122 — all green; sync checker green;
   clippy clean at CI parity.
