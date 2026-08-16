# Phase 21 — writable DAX (scratch-backed writable mappings + commit-time ingestion)

Date: 2026-08-16. Status: LANDED 2026-08-16 — gate21 16/16, gate13
14/14 with the B4/B5 arms inverted to this contract (debug + release
binaries), cargo test -p agentvfs 377/377, house clippy clean. Two
implementation bugs the gate's first run caught and closed: scratch
(re)materialization lacked a RAFS-base fallback for nodes rolled back
to a root where their path is base-only (W4 zeroed-scratch / W5
restore EIO), and attr_for/attr_reply_flags ESTALE'd on that node
state. Recorded semantics: live-fd fstat may lag the rolled-back size
by the guest attr timeout (fresh-open is exact); a no-write rollback
with a live WRITE mapping creates a base-content-identical overlay
entry at the next commit. gate9d r4 pin 366 → 377. Full record:
explore.md "What Remains Open" DAX bullet.

Owner-directed continuation of the
explore.md open item "Writable DAX (copy-up + dirty tracking at checkpoint)
stays a separate phase." (Original SCOPED text below.)

Parent records: Phase 13 spec 2026-08-13 (DAX v1 — the write hole this
phase closes; its "v1 narrowings" section names this phase verbatim);
explore.md §4g (DAX v1 A/B; the matrix stays non-DAX); Phase 14
(rename-stable identity — scratch backing must not disturb node identity);
Phase 4 (durability tiers — ingestion rides the Tier-3 commit boundary);
Phase 17 (deferred Tier 2 precedent for contract edits — none here);
Phase 6 (fork state blob); Phase 20 (pack-store format-compat precedent:
fail closed on version skew).

## 0. What this changes, and why that is legitimate

DAX v1 keeps base regular files immutable under a DAX mount: `copy_up`
declines every mutation trigger of a marked file with EACCES
(vfs.rs:2486), and a WRITE SETUPMAPPING is declined EACCES
(vfs.rs:5252). The constraint underneath (Phase 13 spec lines 89–98, the
gate13 v32 bug): the guest caches S_DAX on a live inode and cannot
un-mark it, so the daemon can never let a marked inode's backing flip to
the plain overlay path — the next read fault would demand a SETUPMAPPING
we cannot serve from CAS chunks (ENOSYS, and upstream fuse DAX has no
per-file fallback).

The v1 dodge was to forbid the flip by forbidding the mutation. This
phase removes the hole by making the flip unnecessary: **a marked file
stays DAX-marked forever, and after copy-up its window mappings target a
daemon-owned per-inode scratch file instead of the shared read-only
blobcache fd.** The guest cannot tell the difference (same inode, same
S_DAX, same window offsets); the daemon gains a mutable, host-side,
fsync-able data plane that the checkpoint path can ingest into CAS on
the existing Tier-3 boundary.

This is legitimate because it changes no recorded claim: file-granular
rollback/branch semantics unchanged (scratch content becomes CAS content
at commit), the durability contract gains exactly one sentence (below),
and the read-only v1 path is byte-identical when no marked file is
written (gate13 stays the regression proof).

## Goal

1. Guest in-place and `MAP_SHARED|PROT_WRITE` writes to DAX-marked base
   files succeed and read back correctly through the window (inverts
   gate13 B4).
2. Checkpoint persists window writes into CAS at file granularity;
   rollback reverts them, including through mappings that stay live
   across the rollback.
3. Fork/restore carries written content: a child resumed from a snapshot
   taken after guest writes sees the written bytes through its
   re-established writable mappings.
4. No regression on the v1 read-only arms (gate13 14/14 unchanged) and
   no checkpoint-latency regression past the §4f band on the §4k dig
   config when no marked file is written (the common case must be free).

Kill bar: rollback coherence under a live mapping cannot be made correct
without a daemon-initiated guest unmap (which does not exist upstream),
or dirty-ingestion cost blows the commit budget on the write arm
(pre-registered: commit p95 regression > 2× the §4f band on the W3 dig
below) — in either case the phase lands gated-off like Phase 20 S1.

## Scoping verdict (what exists, what's missing)

Exists:

- **The full v1 map pipeline** (`dax_map_node_range`, vfs.rs:3929):
  range rounding, chunk materialization, fd open, one SHMEM_MAP. The
  scratch branch reuses its tail (map fd at offset, record registry).
- **WRITE flag plumbing end-to-end**: the vendored FC fork already maps
  `PROT_READ|PROT_WRITE` when `VhostUserMMapFlags::WRITABLE` is set
  (thirdparty/firecracker src/vmm/src/devices/virtio/fs/device.rs:196);
  vhost-user SHMEM_MAP carries the flags verbatim. No FC change.
- **A single serialization boundary for committed state**:
  `CheckpointHandle::commit` (vfs.rs:790/1297) is the Tier-3 point every
  checkpoint, fork capture, and auto-checkpoint rides; the gate9d/gate9e
  capture flows checkpoint before stop/snapshot (gate9d line 1529 and
  the FC arms' pre-capture quiesce), so a commit-time hook covers the
  fork path with no flow changes.
- **A registry of live mappings** (`dax_maps`, vfs.rs:913) already keyed
  by window offset with node/foffset/len — the dirty-tracking substrate.
- **The rollback quiesce + generation bump** (`swap_tree`,
  vfs.rs:1636+): mutations barrier and guest cache invalidation already
  happen under one hold; scratch re-materialization joins it.
- **Fail-closed format levers**: STATE_BLOB_VERSION (vfs.rs:602) and the
  Phase 14 v1→v2 precedent.

Missing (this phase builds):

- Scratch file lifecycle (create at copy-up, ingest at commit,
  re-materialize at rollback/restore, wipe at mount, unlink at forget).
- WRITE acceptance in `setupmapping` + the scratch branch in
  `dax_map_node_range`.
- The mark-extension: `entry_for`/`attr_reply_flags` must keep serving
  FUSE_ATTR_DAX after copy-up (today base-only, vfs.rs:2388).
- Commit-time ingestion of dirty scratches into CAS through the existing
  chunk write funnel.
- `DaxMapRec.writable` + StateBlob version 3.

## Design

### 1. The one rule: the mark never lapses

A file under `dax_prefixes` (minus excludes) carries FUSE_ATTR_DAX in
every lookup/getattr/setattr reply for its whole lifetime, across
copy-up. The mark predicate stays path-based (`dax_marks_node`,
vfs.rs:2363); `entry_for` and `attr_reply_flags` extend from
"base-backed regular file" to "base-backed regular file OR
scratch-backed overlay node". A mismatched attr reply is the
`fuse_dax_dontcache` dentry-flip trigger (the attr_reply_flags comment
at vfs.rs:5309) — the extension keeps the reply bit-stable per inode.

### 2. Scratch backing at copy-up

`copy_up` on a marked base regular file no longer declines. It runs the
existing body (base content → CAS chunks, real overlay entry) and then
materializes a flat scratch file at `<store-root>/dax-scratch/<node-id>`:

- content = the full base file bytes (read via the existing base-content
  path; sparse-write is a follow-up lever, not v2),
- perms 0600, fsync'd (file + dir) before the copy-up returns — the
  scratch is the mutable data plane; its creation obeys the same
  durability discipline as a staged write,
- the inode-table node records `scratch: true`; a daemon-wide registry
  (`Mutex<BTreeMap<u64 /*node*/, ScratchRec>>`) holds
  `{ path, dirty: bool, live_write: bool }`.

Directories, unmarked files, and virtual-dir materialization are
untouched. The EACCES decline stays for exactly one case: a WRITE
SETUPMAPPING arriving for a node with no scratch backing (a base file
never opened with write intent — "unreachable in the harness" per the
v1 spec; stays loud fail-fast).

### 3. The map pipeline's scratch branch

`dax_map_node_range` today hard-guards `Backing::Overlay` with ENOSYS
(vfs.rs:3941). New branch order:

1. Node scratch-backed → map the scratch fd: `fd_offset = map_start`,
   scratch is flat, so the whole chunk-resolution/materialization
   pipeline is skipped; the EOF clamp, page-end rounding, and
   SHMEM_MAP tail are reused. Flags pass through — READ requests map RO,
   WRITE requests map RW.
2. Base-backed marked file → the v1 blobcache RO path, unchanged.
3. Anything else → ENOSYS, unchanged.

`setupmapping` drops its WRITE decline; acceptance is exactly "node is
scratch-backed". `DaxMapRec` gains `writable: bool` (the WRITE flag
bit); the registry insert records it, and sets the node's ScratchRec
`live_write = true` when writable.

### 4. Dirty tracking (v2 = conservative, whole-file)

Guest window writes produce no FUSE ops — that is the point of DAX — so
the daemon's dirty knowledge is necessarily potential-based: a node is
dirty from the moment any WRITE mapping is granted until the next
ingestion. FUSE-side mutations of scratch-backed nodes (truncate via
setattr, utimens) also set dirty. No per-page or per-range tracking in
v2; the recorded levers (follow-ups, not this phase):

- `KVM_MEM_LOG_DIRTY_PAGES` on the window memslot (registered with
  flags:0 today, vm.rs:453) + `get_dirty_bitmap` coverage — verification
  grade only; content belongs in CAS, not the RAM image.
- Range-restricted re-ingest from the registry's WRITE-map ranges.
- Host-side uffd-WP / soft-dirty on the window VA.

### 5. Commit-time ingestion (the Tier-3 hook)

`CheckpointHandle::commit` gains a pre-serialization step, inside the
existing WorkingTree lock hold:

1. For every ScratchRec with `dirty`: chunk the scratch file through the
   existing write funnel (the same CHUNK_SIZE slicing + manifest shape
   copy_up uses, vfs.rs:2505+), giving the tree entry new content hashes;
   CAS dedup makes unchanged chunks free in bytes — the cost is one
   read+hash pass per dirty file.
2. fsync discipline identical to the existing commit (pack sync already
   lives inside the funnel path).
3. Clear `dirty`; keep `live_write` as-is (mappings survive a commit).

Whole-file re-ingest is the v2 shape. Sizing note: the marked trees are
the bulk-byte read-hot trees (`/opt/miniconda3`, `/usr`); dig workloads
do not write them by default, so the common-case checkpoint cost is a
registry scan (≈free — goal 4). The write arm's cost is measured (W3).

### 6. save_state forces ingestion

Fork captures committed state (`restore_state` rebuilds from the
recorded root; uncommitted WorkingTree delta does not ride the blob).
Window content is uncommitted until ingested, so `save_state` must not
capture with a dirty scratch outstanding: if any ScratchRec is dirty,
`save_state` runs the §5 ingestion + commit first (advancing the branch
ref), then serializes. The gate flows already checkpoint pre-capture,
making this a no-op there; the force exists for the bare-`save_state`
path. Assertion stays: staged/dirty handle state clean — scratch is not
handle state.

### 7. Rollback coherence under live mappings

Rollback swaps the committed tree; a scratch file backing a live WRITE
mapping would keep serving pre-rollback bytes — the guest's dmappings
survive (there is no daemon-initiated unmap in virtio-fs DAX;
REMOVEMAPPING is guest-initiated, and the kernel-dax patch only covers
the guest's own evict path). Coherence is instead by content replacement
in place, inside `swap_tree`'s existing barrier + generation bump:

- For every scratch-backed node present in the target tree:
  re-materialize the scratch from the target tree entry's CAS content,
  in place (pwrite; window pages are MAP_SHARED — the swap is
  immediately guest-visible, no page cache between).
- Shrink under a live mapping: do NOT ftruncate below the live mapped
  extent while mappings exist (a guest touch past EOF SIGBUSes the VMM);
  zero-fill the tail instead and defer the truncate to the last
  REMOVEMAPPING/forget.
- Node absent in the target tree: scratch content zeroed; the node's
  generation bump (already in swap_tree) makes path lookups fail
  naturally; live mappings keep the zeroed pages until the guest drops
  them (the POSIX-unlinked-fd semantic, extended to the window).

### 8. fsync and the durability contract

`fsync`/`fsyncdir` on a scratch-backed node fsyncs the scratch fd
(metadata + data), then proceeds as today. Contract addition (one
sentence, to land in the Phase 4 durability statement and explore.md):
**guest writes through a DAX window are durable at the same points as
FUSE-path staged writes — an explicit fsync (scratch) or the next
checkpoint (CAS) — and a daemon crash loses un-checkpointed window
content exactly as it loses un-committed staged writes.** Mount with DAX
enabled wipes `dax-scratch/` before serving (crash recovery replays from
the committed root; orphan scratches are not re-adopted).

### 9. StateBlob v3

`STATE_BLOB_VERSION` 2 → 3; `DaxMapRec` gains `writable: bool`. v2 blobs
decode with `writable: false` (serde default) and restore exactly as
today (all-RO re-maps — accurate for a v2 capture). v3 blobs into a
v2 daemon fail closed on the version check (the Phase 20 precedent: a
new-format consumer errors, never silently downgrades — a silently RO
re-map would SIGBUS the resumed guest's first write).

`restore_dax_mappings` (vfs.rs:4041) per record: `writable` →
re-materialize the node's scratch from the (just-restored) tree, then
re-map RW; `!writable` → the v1 blobcache path. All under the existing
REPLY_ACK fence before guest resume.

### 10. Lifecycle edges

- **unlink/forget**: last forget of a scratch-backed node removes the
  scratch file + registry entry (after removing live mappings from the
  registry; the guest's own dmapping teardown precedes forget).
- **rename**: Phase 14 identity is path-independent; scratch follows the
  node id, rename touches no scratch state. (Regression-pinned.)
- **truncate down / up**: copy_up already ran (setattr triggers it);
  ftruncate the scratch; the guest's truncate path invalidates its own
  dmappings and re-faults.
- **hard link**: `link()` propagates the Phase 14 group id; the scratch
  registry keys on node id — a second name to the same node shares the
  scratch (matches the shared-content semantic).

### 11. Non-goals (recorded, not built)

- QEMU vhost-user DAX (v1 is FC-only; stays so).
- Ranged/page-granular dirty tracking (§4 levers).
- Daemon-initiated guest dmapping invalidation (does not exist
  upstream; §7 is the workaround).
- Scratch eviction/memory pressure handling (scratches are per-dirty-
  marked-file; the marked trees are the read-hot bulk trees by policy).
- GC of ingested-then-orphaned CAS objects (CAS has no GC anywhere).

## Test plan (src/agentvfs/tests/dax.rs additions)

1. `dax_write_mapping_accepted_after_copy_up` — WRITE SETUPMAPPING on a
   copied-up marked node succeeds; flags reach the (fake) handler.
2. `dax_write_mapping_without_scratch_still_declined` — the EACCES
   fail-fast stays for a never-copied-up base node.
3. `dax_copy_up_materializes_scratch_with_base_content` — scratch file
   exists, byte-equal to base, registry entry present, node still
   FUSE_ATTR_DAX-marked in lookup/getattr replies.
4. `dax_scratch_writes_ingested_at_commit` — write bytes into the
   scratch, commit, read the tree entry from a fresh WorkingTree:
   content matches; registry dirty cleared.
5. `dax_save_state_with_dirty_scratch_forces_commit` — blob's root
   reflects the written content (restore-side readback oracle).
6. `dax_restore_remaps_writable_with_content` — v3 blob with a writable
   record restores: scratch re-materialized, re-map RW, content oracle.
7. `dax_rollback_rematerializes_live_scratch` — write, rollback, scratch
   bytes equal the rolled-back content; shrink case: tail zeroed, no
   truncate under the live mapping.
8. `dax_stateblob_v2_decodes_readonly` — compat cell.
Plus: the existing 10 v1 tests must pass unchanged (read-only path
byte-identical).

## Gate plan — scripts/gate21-writable-dax.sh (FC, kernel-dax guest)

Shape: gate13's fixture (FC fork + kernel-dax vmlinuz + workbench base),
DAX marks on a writable-exercise prefix. Arms:

- **W1 write hole inverted**: in-place `dd` to a marked base file
  succeeds in-guest; read-back through the window oracle; daemon log
  carries NO `DAX (write mapping|base-file mutation) declined` line.
- **W2 mmap MAP_SHARED|PROT_WRITE**: write via mapping, msync, oracle.
- **W3 checkpoint persistence**: checkpoint after W1/W2 writes; content
  oracle from a fresh tree read + store_dump; commit p95 recorded
  against the §4f band (no-write arm must be flat; write arm sized).
- **W4 rollback under live mapping**: write → rollback → guest reads
  pre-write content through the SAME still-mapped window offsets
  (re-materialization proof), plus a shrink case.
- **W5 snapshot → kill → restore**: write, checkpoint, FC snapshot,
  kill, fresh daemon+FC, "re-established N DAX mappings (M writable)",
  written bytes oracle, plus one post-restore window write persisted at
  the next checkpoint.
- **W6 regression**: gate13 14/14 (v1 read-only arms), cargo test
  -p agentvfs, clippy -D warnings.

Ship bar: W1–W5 PASS + W6 green + goal-4 overhead held. Miss → land
gated-off (`AGENTVFS_DAX_WRITABLE` env, default off) with the dig
recorded — the Phase 20 S1 outcome class.

## Risks

- **The dontcache flip**: any attr-reply path that drops FUSE_ATTR_DAX
  for a scratch-backed node re-triggers the eviction class the kernel
  patch only partially fixes. Mitigation: §1's single predicate + the
  attr_reply_flags consistency test.
- **SIGBUS surfaces**: mapping past scratch EOF, truncate under a live
  mapping, rollback-shrink under a live mapping. Each has a stated rule
  (§3 page-end clamp, §10, §7); the gate exercises all three.
- **Ingestion cost surprise**: a dig that writes GBs under marked
  prefixes pays whole-file re-ingest per checkpoint. Bounded by policy
  (marked = read-hot trees) and measured by W3; the ranged lever is the
  recorded escape.
