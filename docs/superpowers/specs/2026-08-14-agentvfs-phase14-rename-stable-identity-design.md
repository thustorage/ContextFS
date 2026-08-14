# Phase 14 — rename-stable overlay identity (birth-id inode keys)

`NodeKey::Overlay` is keyed by path, so identity changes whenever the entry
(or any ancestor) moves. Rename is two separately-locked steps — the
WorkingTree move, then the inode-table `rewrite_prefix` rekey — and a lookup
racing the window resolves the moved entry, misses the not-yet-rekeyed
reverse map, and mints a duplicate nodeid for the same file: st_ino/attr
aliasing, the incoherence class the gate14 release-nydusd fix
(baselines-config.md §4d) eliminated. Latent only under multi-worker serving
— unreachable in the single-queue vhost-user configs gated to date — and
recorded in docs/explore.md as the blocker to close **before anyone raises
vhost queue counts**.

Why now: the Phase 13 cold-boot A/B (baselines-config.md §4g) narrowed the
§4b fs+mm residual — data-plane round trips are refuted (cold ≈ warm through
local vhost-user), leaving /testbed small-file + metadata round trips as the
prime suspect. Multi-queue serving is the claim-preserving reducer for that
path, and this race is its recorded precondition. This phase makes identity
multi-worker-safe; enabling queue counts is the NEXT phase.

## Goal

Make overlay identity invariant under rename: a live file's `NodeKey` never
changes for a rename — only copy-up (`Base` → `Overlay`) and group-join
(`link`) re-key, and those under one critical section. Resolve becomes
race-free under multi-worker serving via optimistic revalidation. The
path-keyed identity class is deleted wholesale.

## The race, precisely

All three windows are two separately-locked steps with a resolver able to
run between them (single queue serializes FUSE ops today, so none can fire):

1. **rename**: `wt.rename_dir/rename_entry` (WT lock) →
   `table.rewrite_prefix(from, to)` (table lock). A racing resolve of the
   NEW path: WT hit → key `Overlay(new_path)` → reverse-map miss (the node
   is still keyed `Overlay(old_path)`) → `get_or_alloc` mints a duplicate
   nodeid. A racing resolve of the OLD path: WT miss → RAFS fallback →
   `Base(rafs_ino)` → aliases the node that is about to move (or mints a
   base node for what is now overlay content).
2. **copy-up**: `wt.upsert` (entry materialized) → `set_backing` + `rekey`
   (separate table ops). A resolve between the WT upsert and the rekey reads
   the new entry, computes `Overlay(path)`, misses the still-`Base(ino)`
   reverse map → duplicate nodeid.
3. **create vs unlink**: create's `wt.upsert` + `get_or_alloc` interleaved
   with unlink's `hide_path` + `mark_deleted` can mint a node for a
   tombstoned entry or alias a recycled path identity.

## Design

### 1. Inode id in the attrs side-table (AVAT tag 4)

Every overlay entry carries a minted **inode id** (32 bytes) in its attrs
block — the "generalize `OverlayGroup` so every entry has one" step from
docs/explore.md; plain files become single-member groups.

- New AVAT record: `tag = 4 (inode_id)`, `len = 32`, payload = the id.
  (Old decoders reject unknown tags loudly — see Format & migration.)
- Mint (deterministic):
  `inode_id = blake3("agentvfs-inode" || content_hash_at_creation || len_u32_le || creation_path)`.
  Minted at: `create`/`mknod`/`mkdir`/`symlink` (the new entry's content
  hash; dirs/specials use ZERO_HASH), `copy_up` (the copied content's hash +
  the entry's path), `ensure_ancestors` virtual-dir synthesis (ZERO_HASH +
  path), ingest (entry hash + path).
- Properties:
  - *Deterministic*: identical ingest + identical op stream ⇒ identical ids
    ⇒ identical tree hashes. Cross-store dedup and cross-host fetch
    (gate 9.5/9e) are unaffected; the matrix store readings stay comparable
    within a config.
  - *Unique per live tree*: an id names at most one entry or one hardlink
    group. The creation path is in the derivation, so two same-content files
    at different paths differ; link propagation is intentional sharing;
    rename-over deletes the destination first; delete-then-recreate at one
    path with identical content re-derives the same id, which is safe —
    `mark_deleted` retires the old key from the reverse map, so the new
    incarnation mints a fresh nodeid and the old zombie stays reachable by
    nodeid only.
  - *Zero hot-path cost*: `resolve_node`/`dir_snapshot` already read the
    attrs block for every WorkingTree-hit child (mtime lives there since
    Phase 4), so the id is extracted from a block already in hand.
- `link()`: the new member INHERITS the source's id (propagation), replacing
  the v2 content+membership derivation. `derive_link_group_id` is deleted.
  Existing members' attrs blocks are no longer rewritten at link — group
  join drops from O(members) attrs rewrites to O(1).

### 2. NodeKey unification

```rust
pub enum NodeKey {
    Base(u64),           // RAFS inode number (rename-proof already)
    Overlay(Hash),       // the entry's inode id (birth id)
    OverlayShared(Hash), // same id, carried by ≥2 live entries (hardlink group)
}
```

`Overlay(Vec<u8>)` (path-keyed) and `OverlayGroup(Hash)` are deleted; group
members share one id by `link()` propagation. `OverlayShared` is an
implementation refinement beyond the spec sketch: since every entry now
carries an id, the block alone no longer discriminates groups from plain
files — and `sever_node`'s survivor handling plus `overlay_stat`'s nlink
early-return both need that discrimination without an O(tree) scan. The
`agentvfs.shared` reserved xattr mirrors membership in the block (set at
`link()` on every member, cleared from the last survivor), and the key
variant mirrors it in the table; both flip only inside the identity-lock
section, and the id VALUE never changes. Sites that branched on
`OverlayGroup` (sever survivor scan, create-over-member truncate,
generation bumps) match `OverlayShared` instead — semantics unchanged.
`rename_entry_with_store`'s sibling-rename no-op compares tag-4 ids.

### 3. Concurrency protocol (the actual race fix)

Lock order stands: **table → WorkingTree → ObjectStore** (inode_table.rs).
Birth ids make the resolve key a pure function of the entry's attrs —
invariant under rename — which is what removes the table work from rename;
the protocol below covers the operations that DO change identity
(copy-up, create, unlink, group join).

- **Publishers** (`copy_up`, `rename`, `link`, `unlink`/`rmdir`,
  `create`/`mknod`/`mkdir`/`symlink`, rollback/branch swaps): one table-lock
  critical section covers the WorkingTree publish AND every identity-table
  transition (`set_backing`/`rekey`/`mark_deleted`/`get_or_alloc`/
  generation bumps). Content IO (base reads, blob writes, attrs writes) is
  prepared BEFORE the section; the hold is map ops only.
- **Resolvers** (`resolve_node`, `dir_snapshot`): optimistic two-phase.
  Probe unlocked: WT lookup + attrs read + RAFS fallback (all IO here).
  Then under the table lock: RE-VALIDATE — re-lookup the WT at the probed
  path and require the same entry kind + attrs hash; on divergence drop the
  lock and re-probe (the entry moved, was tombstoned, or was copied up
  mid-probe). Key derivation and `get_or_alloc` happen under the lock from
  the revalidated entry. A resolver therefore linearizes wholly before or
  wholly after any publisher's section: copy-up yields either the `Base`
  hit or the `Overlay(id)` hit, never a duplicate.
- **Rename** under the protocol: the WT move plus the path-cache scan
  (§4) run inside the critical section; identity keys are untouched. A
  racing resolver computes the SAME key from the moved entry's attrs; the
  revalidation absorbs the from-side tombstone / to-side appearance as
  probe-vs-lock divergence and retries. No interleaving aliases.

### 4. What rename keeps: a locked path scan (V-A); O(1) chains deferred (V-B)

`node.path` remains the mutation-dispatch path source (every FUSE op builds
`join_path(parent.path, name)`), so paths must stay fresh for live nodes.
V-A (this phase): `rewrite_prefix` survives as a PATHS-ONLY scan — all key
rewriting deleted from it, from `update_path` (keeps its survivor
re-pointing path branch), and from `rekey` (survives only for the copy-up
`Base` → `Overlay` flip) — executed inside rename's critical section.
Correct under multi-worker; O(live table nodes) per dir rename (10^3–10^4
nodes ⇒ sub-ms, no IO) — an acceptable, recorded trade.

V-B (deferred, explore.md's full shape): per-Node `(parent, name)` dentry
chains, path derived by root-walk, rename = O(1) table work, `node.path`
demoted to a hint, `rewrite_prefix` deleted wholesale. Pursued only if the
V-A scan measures hot under multi-queue serving; the identity groundwork
here is unchanged by it.

### 5. Format & migration

- **AVAT**: tag 4 added (§1). Pre-v3 daemons reject unknown tags with
  `Corrupt` — v3 attrs blocks are unreadable to them. The store is stamped
  v3 at first v3 mount; mixed-version clusters are unsupported (recorded,
  like every prior format step).
- **AVT2 tree bodies**: UNCHANGED — entries carry attrs by hash; the id
  rides the side-table, not the tree body.
- **Fork StateBlob**: `STATE_BLOB_VERSION` 1 → 2. Pre-v2 blobs fail decode
  or the version check (both `InvalidData`, loud — a 32-byte path key could
  otherwise deserialize as a Hash). All gated fork/restore flows are
  same-binary; cross-version fork blobs were never a supported surface.
- **v2 store migration**: first v3 mount of a store lacking the `format`
  marker walks the rebuilt live tree once, before serving: entries with a
  tag-3 `link_group` keep the gid AS their inode id (it is already a unique
  opaque group id — group migration is free); entries without mint
  `blake3(domain || entry.hash || path)`; ids shared by ≥2 live entries
  gain the `agentvfs.shared` marker; entries with no attrs block gain one
  carrying just the id. Rewritten blocks land in the delta and persist at
  the first commit; the marker (`format` = "3\n") is written after a clean
  walk so later mounts skip the pass. Deterministic, O(tree) once per old
  store. Post-migration invariant: every overlay entry carries a block with
  an id — `child_identity` fails LOUDLY (EIO, corruption class) on a
  missing id rather than falling back to path keys. Rolling back to a
  pre-migration root is unsupported (same loud failure).
- **C++ desktop stack**: shares none of this code; its own inode/attr
  coherence is the separate, recorded audit (§4d residual hazards).

### 6. Deleted machinery

- `derive_link_group_id` (content+membership hashing) — propagation
  replaces it. v2 gids in old stores ride on as opaque ids (§5).
- Key rewriting in `rewrite_prefix` / `update_path` / `rekey` — identity is
  no longer path-derived; `rekey` survives only for copy-up.
- The v2 link-group test semantics ("id changes exactly when membership
  changes") are REPLACED by v3 semantics ("id is stable for the group's
  life; membership changes rewrite nothing"); tests re-pinned accordingly.

### Performance shape

- Resolve: unchanged IO (attrs already read), +1 WT re-lookup under the
  table lock (map op). Rename: zero identity work; a sub-ms locked path
  scan per dir rename. Link: O(members) → O(1) attrs writes. Create/mkdir:
  +32-byte record in a block that already exists. Every overlay entry
  carrying an attrs block makes trees marginally fatter (≈50 B/entry) — a
  one-time store-reading step at the cutover, recorded like prior format
  steps.

## Non-goals

- Enabling multi-queue serving (vhost queue-count config + matrix A/B) —
  the NEXT phase; this phase makes it safe.
- V-B dentry chains (§4).
- Writable DAX, metadata readahead/batching beyond readdirplus — separate
  recorded items.

## Files

- `src/agentvfs/src/attrs.rs` — tag 4, mint function, decoder.
- `src/agentvfs/src/inode_table.rs` — `NodeKey` unification; delete key
  rewriting; `rewrite_prefix` paths-only.
- `src/agentvfs/src/vfs.rs` — publisher critical sections; resolver
  revalidation; `child_identity` on tag 4 (loud on missing); link
  propagation; copy-up mint; StateBlob v3.
- `src/agentvfs/src/working_tree.rs` — sibling-rename via tag-4 id; group
  scans read tag 4.
- `src/agentvfs/src/ingest.rs` — mint at ingest (per-entry blocks; group
  propagation replaces `finalize_hardlink_groups` derivation).
- Store format stamp + migration walk (mount path).
- Tests: attrs/table/vfs units re-pinned; new forced-interleaving
  resolve-vs-rename/copy-up/unlink concurrency stress asserting
  one-node-per-id; migration test on a v2 fixture.

## Gate plan

- Unit: tag-4 round-trip + loud unknown-tag reject; mint determinism and
  path-uniqueness; table identity invariants (rename changes no keys;
  copy-up rekeys; sever/survivor; restore rebuilds).
- Concurrency: thread-storm + hook-forced interleavings of resolve vs
  rename/copy-up/unlink asserting no duplicate nodeids per id.
- Migration: v2 fixture mounts, ids minted, commit persists, rollback
  replays, fork blob v3 round-trips.
- Regression: gate2 (readpath), gate4 (mutation + durability), gate9d (FC
  memory COW — fork blob) green; gate14 record matrix green;
  `cargo test -p agentvfs` pin re-stamped from 320 (gate9d convention).
- Smoke (the next phase's enabler, optional here): boot with vhost queue
  count 2 + parallel rename/lookup stress — the race class demonstrated
  dead before multi-queue is productized.
