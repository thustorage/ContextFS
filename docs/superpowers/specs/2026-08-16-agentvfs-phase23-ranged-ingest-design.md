# Phase 23 — ranged CAS ingestion (v4 chunk-list identity)

Date: 2026-08-16. Status: LANDED 2026-08-16 — gate23 22/22 (A/B decision
cell SHIPS: v4-ranged commit over-idle 9–10 ms vs v3 whole-file 104–111 ms
at the 256 MiB / 4 KiB-dirty-burst shape — commit wall scales with dirty
bytes, not file size; v3 arm tracked-but-declining pins the
version-driven fallback), cargo test -p agentvfs 405/405, house clippy
pins clean. gate23's first run caught and the fix round closed two
product bugs: (1) the splice's one-live-writable-mapping precondition was
unreachable on real guests — a large MAP_SHARED region faults in 2 MiB
granules, so one node legitimately holds many mappings; `attribute` now
returns file-offset spans directly (each page resolves to its unique
covering mapping, shifted by that mapping's foffset) and the precondition
is gone; (2) save_state's dirty fetch deadlocked against snapshot/create
(the fetch is a synchronous HTTP callback into the FC that is itself
synchronously waiting for this state blob — circular wait, broken only by
the 5 s read timeout) and its flag-only conservative fallback then MISSED
bitmap-only dirt — window content lives outside the RAM image, so a fork
could silently lose the last window writes; save_state now never fetches
and re-arms every live-write scratch for the conservative pass (§3a).
First-run gate miscalibration also recorded: the warmup commit splices
from the FIRST post-copy-up commit because copy_up's own chunked path
mints the predecessor manifest at the fault (t3 recalibrated).
gate9d r4 pin 380 → 405. Full record: explore.md "What Remains Open"
DAX bullet.

Owner-directed continuation of the Phase 22 deferral recorded verbatim in
explore.md ("Deferred: ranged ingestion proper (the hash-composition/v4
decision above) — the bitmap already tells WHICH chunks changed, so
funding it is a hash-identity call, not a tracking call"). The owner made
the call 2026-08-16: **v4 chunk-list entry identity**.

Parent records: Phase 21 spec 2026-08-16 (scratch-backed writable
mappings + commit-time ingestion — the whole-file pass this phase makes
ranged); Phase 22 notes (explore.md "What Remains Open" DAX bullet —
KVM-window dirty bitmap, fetch-and-clear contract, airtightness); Phase
8.5 (chunked blob storage — chunk records + manifest, whole-file blob
hash as identity); Phase 20 (store version-file precedent: mode recorded
at creation, read at open, old binaries refuse; "fail closed on version
skew"); Phase 14 (identity is a minted inode id — content identity is a
separate axis, untouched here).

## 0. What this changes, and why that is legitimate

Phase 21/22 ingestion (`ingest_scratch_node`, vfs.rs:1203) reads and
hashes the WHOLE scratch file at every commit where the node is dirty:
one `blake3("blob" ‖ le64(len) ‖ content)` streaming pass plus one
`write_chunk` per 1 MiB slice. CAS dedup makes the unchanged chunks free
in BYTES; the cost that scales with file size instead of dirty size is
the read+hash pass. Phase 22's bitmap already names the dirty pages, so
the chunks needing re-hash are known exactly. What blocks reusing the
clean chunks' stored hashes is the content identity: the tree names
chunked content by the whole-file stream hash, which is not composable
from chunk-level values.

**Why the hazmat escape is refuted on paper (no spike needed).** The
recorded alternative was blake3 1.8.5 hazmat
(`merge_subtrees_{non_root,root}` + `left_subtree_len`). Composition
requires each reused piece to be a blake3 subtree CV of the hashed input.
The input is `"blob" ‖ le64(len) ‖ content` — a 12-byte prefix — so
content byte 0 sits at input offset 12 and every 1 MiB CAS-chunk boundary
sits at input offset ≡ 12 (mod 1024): no CAS chunk's content is an
aligned subtree of the prefixed stream, hence no value derivable from
stored chunk records can serve as its CV. The stored chunk hashes are
additionally over `"chunk" ‖ le64 ‖ payload` bodies
(`object_store.rs:283-285`) — a different input entirely. Composing the
legacy identity from chunk-level data is therefore impossible without
re-reading the content, at any blake3 API level. The only escape that
removes the pass is an identity that does not stream the content.

**The v4 identity.** For chunked blobs (> CHUNK_SIZE = 1 MiB) the tree
names content by the MANIFEST-BODY hash:

```
identity = object_hash(b"bman", le64(total_len) ‖ count u32 ‖ count × 32B chunk_hashes)
```

— the exact body layout `write_manifest` already appends
(`object_store.rs:307-311`), hashed under its own tag. Dedup semantics
are preserved (identical content ⇒ identical chunk list ⇒ identical
identity); ≤ 1 MiB blobs keep the whole-blob `"blob"` record and legacy
identity (they are not chunked — nothing to splice).

This is legitimate because it changes no runtime claim: file-granular
rollback/branch semantics unchanged (a tree entry still names exactly one
content), the durability contract is untouched (same records, same Tier-3
boundary, same pack ordering), reads are key-based index lookups that
already resolve any stored key, and the mode is recorded in the store
`version` file — one store, one identity mode, no per-open flags (the
Phase 20 precedent). What changes is the CONFORMANCE surface: the same
content ingested under v3 vs v4 yields different tree roots, so every
oracle that compares roots/hashes across implementations or store
versions must be re-pinned (§5).

## Goal

1. Commit-time scratch ingestion on a v4 store, tracked mode, costs
   O(dirty chunks): clean-chunk hashes are reused from the node's current
   manifest; only chunks intersecting bitmap-dirty spans (plus the tail
   on length change) are re-read and re-hashed.
2. Content equivalence: ranged ingestion produces byte-identical reads to
   the Phase 21/22 whole-file pass across every dirty-span shape
   (single page, spanning chunks, tail-only, append-grow,
   truncate-defer).
3. v3 stores are untouched: whole-file pass, legacy identity, all Phase
   21/22 gates green unchanged. The v4 mode is opt-in at store creation.
4. No commit-wall regression on the §4k dig config when no marked file
   is written (the common case stays a registry scan).

Kill bar: the A/B cell (§7) shows the v3 whole-file arm matching or
beating v4-ranged on commit wall at the ≥256 MiB / small-dirty-burst
shape — i.e. the hash pass was not hot after all — in which case the
identity change lands gated-off (Phase 20-S1 precedent) and the ranged
path is recorded as refuted-by-measurement.

## Scoping verdict (what exists, what's missing)

Exists:

- **Exact dirty knowledge**: `dax_dirty::attribute` (dax_dirty.rs:157)
  already walks every dirty page and finds its covering writable mapping
  — extending it to per-node page RANGES is a collection change, not new
  evidence. Airtightness (unattributed == 0 ∧ live writable mapping) is
  already the skip condition (vfs.rs:1144).
- **The manifest read path**: key-based record lookup + `pread_chunk`
  iteration (`object_store.rs:319+`, pack_store bman decode); nothing on
  the read side derives the key, so v4 manifests are transparent to any
  reader that has the record.
- **The old-manifest source**: the node's current tree entry names its
  content hash; a `bman` record under that hash yields the previous chunk
  list (miss ⇒ not chunked or base-only ⇒ whole-file fallback).
- **The version-file mechanism**: `version_compress`
  (pack_store.rs:213) + creation env (`AGENTVFS_STORE_ZSTD`,
  pack_store.rs:909) + refuse-at-open for unknown versions
  (pack_store.rs:920-928). v4 slots in as two more version values.
- **The ingest funnel's failure contract**: fetch-and-clear re-arm on
  mid-pass error (vfs.rs:1160-1169) is ingest-shape-agnostic.

Missing (this phase builds):

- The v4 identity derivation + version values "4\n" (pack+v4) / "5\n"
  (pack+v4+zstd), creation env `AGENTVFS_STORE_V4`, open-time mode.
- `write_manifest` v4 keying (body hash) and the identity switch at all
  four chunked-blob write sites (§4).
- The ranged splice in `ingest_scratch_node` + per-node ranges from
  `attribute`.
- `IngestStats` reuse/rehash counters + checkpoint verb fields.
- Conformance re-pinning (§5) + gate23 (§7).

## Design

### 1. Store version and mode

`version_compress` becomes `version_mode(content) -> Option<PackMode {
compress: bool, identity_v4: bool }>`:

```
"2\n" => { compress: false, v4: false }   (existing)
"3\n" => { compress: true,  v4: false }   (existing)
"4\n" => { compress: false, v4: true  }   (new)
"5\n" => { compress: true,  v4: true  }   (new)
```

Creation: `AGENTVFS_STORE_V4` (with/without `AGENTVFS_STORE_ZSTD`)
selects "4\n"/"5\n"; absent envs keep "2\n"/"3\n". Open: mode from the
version file, exactly like `compress` today (pack_store.rs:186-188 —
`identity_v4: AtomicBool` rides the same pattern). Old binaries refuse
"4\n"/"5\n" at open via the existing None arm — fail closed. Dir layout
("1\n") gets no v4 mode: the feature is pack-only (the dir backend is the
conformance/oracle backend; recorded, §8).

### 2. Identity derivation at the write sites

One helper on `ObjectStore`:

```rust
/// The tree-entry content identity for a chunked blob. v3: the legacy
/// whole-file stream hash (caller computes it mid-stream).
/// v4: object_hash(b"bman", manifest_body) — no content pass.
pub fn manifest_identity(&self, total_len: u64, chunk_hashes: &[Hash],
                         legacy_stream_hash: Hash) -> Hash
```

v4 ignores the legacy argument (the write sites keep computing it only on
v3 stores — see the ranged path for why it is NOT computed on the v4
ranged path). `write_manifest` gains the v4 keying internally: key =
body hash when the store is v4, caller-supplied otherwise. Sites:

1. `ObjectStore::write_blob` chunked branch (object_store.rs:253-270) —
   the streaming hash already exists; v4 skips finalizing it into the
   key (still cheap to keep for tests; derive by mode).
2. `copy_up` chunked path (vfs.rs:3088-3109).
3. Phase 8.5 staged commit (vfs.rs:3716-3729) — v4 replaces the
   `blob_hash_from_chunks` pass 2 entirely (that pass exists only to
   derive the legacy key; on v4 the chunk list IS the key). This is a
   second, non-DAX win: the staged commit drops its full re-read of
   pack-resident chunks on v4 stores. Recorded in the A/B.
4. `ingest_scratch_node` (vfs.rs:1224-1242) — whole-file fallback shape;
   the ranged shape is §3.

### 3. The ranged splice (tracked mode ∧ v4 ∧ chunked predecessor)

In `ingest_dirty_dax_scratches` (vfs.rs:1087): when `tracked` is Some,
the per-node decision gains the ranged arm. `attribute` returns
`HashMap<u64 node, Vec<(file_off, len)>>` (coalesced dirty spans; the
page walk is unchanged) plus the unattributed count. Spans are computed
in FILE-OFFSET space directly: window offsets are disjoint by
construction, so each dirty page resolves to exactly one live writable
mapping and that mapping's `foffset` shifts it — a node holding MANY
mappings is the normal case (a guest faults a large MAP_SHARED region in
2 MiB granules — gate23's first run showed five write mappings on one
file), and overlapping mappings' spans merge.

`ingest_scratch_node` ranged preconditions (all, else the whole-file
pass): store v4; node not `fuse_dirty`; no `defer_truncate_to`; airtight
for this node (live writable mapping ∧ zero unattributed pages — the
existing condition); the node's tree entry resolves to a Blob whose hash
backs a `bman` record (the predecessor chunk list); predecessor chunk
count == ceil(min(scratch_len, …)/CHUNK_SIZE) for the unchanged prefix —
i.e. length unchanged. Any length change (append/truncate) re-hashes from
the first changed chunk through the tail and reuses the clean prefix —
count arithmetic is the same splice, recorded in the test plan.

The predecessor is usually present from the FIRST post-copy-up commit:
copy_up's own chunked path (§2.2) mints the manifest at the fault, so
even the warmup commit splices (gate23 t3 pins reused=255 rehashed=1 at
the first commit on a 256-chunk file). The whole-file fallback covers:
v3 stores, no-manifest predecessors (base-only entries), and every
non-airtight / fuse-mutated / truncate-deferred shape.

Splice body: for each chunk index, dirty-span intersection ⇒
`read_exact_at` the slice + `write_chunk` (rehash); else reuse the
predecessor hash (no read, no store lookup — the manifest write dedups
the record; chunk existence is guaranteed by the predecessor's
manifest). New identity = v4 body hash of the spliced list;
`write_manifest`; tree update shapes (in-place / link-group /
create-base-only) byte-for-byte unchanged.

Why reuse without an existence check is sound: the predecessor manifest
is reachable from the branch's own committed tree, so its chunk records
are in this store (or its parent chain) — the same invariant the Phase
8.5 Inherited-chunk path relies on (vfs.rs:3698-3702), minus its
existence probe; the probe stays for the cross-store Inherited case and
is skipped only for same-store predecessor reuse. A restore/adopt edge
where the manifest resolves but a chunk is missing is Corrupt at read
time either way — the splice does not widen that window (single-file
pack append order: chunks before manifest, unchanged).

### 3a. save_state never fetches (the snapshot deadlock; gate23 fix round)

The Phase 22 fetch is a synchronous HTTP call into the Firecracker API.
`save_state` runs INSIDE FC's snapshot/create flow: create holds the vmm
lock while synchronously waiting for this daemon's state blob, so a
save_state → commit → fetch would call back into the FC that is itself
waiting for the daemon — a circular wait broken only by the fetch's 5 s
read timeout (gate23's first run measured two serialized stalls), after
which the flag-only conservative filter would ingest NOTHING whose dirt
is bitmap-only — and window content lives outside the RAM image, so a
fork resumed from that snapshot silently serves pre-write bytes. Rule:
**the save_state path never calls the FC API.** It re-arms `dirty` on
every `live_write` scratch and runs the ingestion with `fc_api_sock:
None` — the conservative whole-file pass captures every mapping that
could hold un-committed window writes, preserving Phase 21's "fork
captures window content exactly" guarantee under Phase 22/23 mechanics.
The cost (whole-file ingest of live-write scratches at snapshot) is
bounded by the dirty set and recorded; the user-driven checkpoint path's
fetch is unaffected (no circularity — the daemon's API client, not FC,
drives it). A vhost-user-channel dirty query (backend-req, no API
round-trip) is the unfunded escape if snapshot-time whole-file ingest
ever measures hot.

### 4. The stats and the verb

`IngestStats` (vfs.rs:1183) gains `ranged_chunks_reused: u64` and
`ranged_chunks_rehashed: u64`; the checkpoint verb response
(fs_service.rs:393-400) gains `"dax_ranged_reused"` /
`"dax_ranged_rehashed"`. gate23 parses them for the splice oracle.

### 5. Conformance surface (the owner's call, itemized)

- `tests/pack_conformance.rs`: the dir-vs-pack identical-roots oracle is
  v3-only by construction after this phase (dir has no v4 mode); the
  pack arm matrix gains a v4 cell with its own pinned root, and the test
  documents that v3/v4 roots of the SAME fixture differ by design
  (identity change), with a byte-level read equivalence assertion across
  the two roots.
- `tests/conformance.rs` (C++ oracle): audit `tests/fixtures/gen_corpus.sh`
  for > 1 MiB files. If any exist, the C++ `cas-digest` (src/cas) learns
  the v4 manifest identity in lockstep and the corpus digest is re-pinned
  per mode; if none, add one corpus case so the chunked-identity path is
  pinned on BOTH implementations (the C++ side keeps v3 as its default —
  the corpus run is per-mode explicit).
- `src/agentvfs/src/bin/cas_digest.rs`: gains a mode line in its output
  header so cross-implementation diffing is self-describing.
- Cross-host artifacts (Phase 20-F2 "avsnp2"): unchanged — records are
  key-agnostic on the wire; a v4 store's bundle adopts into a v4 target.
  Mixed-version adoption (v3 source → v4 target and reverse) adopts
  records verbatim and keeps each tree entry's own key: readable, roots
  preserved. Pinned by one adopt cell.
- StateBlob / rollback: no version bump — they carry tree refs, not
  identity derivations (Phase 21's v3 blob format untouched).

### 6. Durability contract

Unchanged. The splice writes the same record types through the same
append funnel with the same ordering (chunks → manifest → tree → ref);
Tier-2/Tier-3 boundaries and the fetch-and-clear re-arm contract are
untouched. The one new sentence for the durability doc: on v4 stores a
tree entry's content key is the manifest-body hash, so crash-recovery
validation that re-derives keys must use the store's mode (the walk
already reads the version file at open).

### 7. Non-goals (recorded, not built)

- v3→v4 re-keying or migration of existing stores (old stores serve
  forever; ranged ingestion is v4-only, v3 keeps the whole-file pass).
- Dir-backend v4 mode; GC of orphaned manifests (CAS has no GC anywhere).
- Ranged ingestion for the FUSE-side write path (the staged commit's
  pass-2 removal in §2.3 is the whole-file win there; per-write ranged
  hashing is the WriteBuffer's existing chunk-index shape already).

## Test plan (src/agentvfs/tests/)

- `v4_store.rs` (new): version matrix create/open (2/3/4/5 + refuse
  unknown + dir-has-no-v4); v4 round-trip (ingest fixture tree →
  byte-identical reads; identical content ⇒ identical root); v3 vs v4
  roots of the same fixture differ, reads equal; "5\n" zstd cell;
  old-binary refuse-at-open simulated by version-file edit.
- `dax.rs` additions: ranged splice equivalence across dirty-span shapes
  (single page; span crossing two chunks; tail-only; append-grow;
  truncate-defer fallback; fuse_dirty fallback; non-airtight fallback);
  reuse/rehash counters exact; save→kill→restore with a ranged commit in
  between (StateBlob carries the v4 key); rollback under live mappings
  (W4 shape) with the predecessor manifest created by a ranged commit;
  kill-during-ingest recovery; v3-store fallback cell (bitmap exact,
  splice declined, whole-file pass taken — counter asserts).
- Staged-commit pass-2 removal: v4 store, Phase 8.5 chunked write commit
  performs zero `pread_chunk` calls (counter-gated test hook).
- `pack_conformance.rs` / `conformance.rs` per §5.

## Gate plan — scripts/gate23-ranged-ingest.sh (FC, kernel-dax guest)

Skeleton of gate22 with the v4 store as the DUT arm:

- T1 splice oracle: large marked file (≥256 MiB), guest dirties a few
  pages per commit; verb response `dax_ranged_reused`/`rehashed` match
  the page arithmetic exactly; `dax_tracked` true.
- T2 content oracle: fresh-daemon plain mount readback hash == in-guest
  write hash (the gate21-W3 oracle shape) after ranged commits.
- T3 rollback under live WRITE mappings after a ranged commit (gate21-W4
  shape; content + shrink-defer).
- T4 save→kill→restore with writable re-maps, post-restore write
  persisted (gate21-W5 shape), StateBlob v3 carrying v4 keys.
- T5 A/B decision cell (pre-registered): v3-whole-file vs v4-ranged,
  same dig (≥256 MiB marked file, small dirty bursts, 3+3 interleaved):
  ship bar — v4-ranged commit wall ≤ v3 wall × (dirty + 1 MiB) /
  file-size, ± the §4f band; kill bar per §Goal. Staged-commit pass-2
  removal reported as a second measured arm (non-DAX §4k dig config,
  commit-wall compare, no bar — information for the record).
  **As shipped (gate23):** the bar is applied to over-idle walls
  (per-arm measured commit minus the same arm's idle commit) so fixed
  commit costs don't swamp the arithmetic: floor — the v3 whole-file
  pass must exceed idle by ≥ 20 ms or the run is inconclusive-loud;
  ship — v4's over-idle ≤ 5% of v3's + 5 ms (the 0.4% chunk arithmetic
  with 12× headroom). The staged-commit cell runs as a guest-created
  256 MiB plain.bin on both arms (t2b, recorded walls, no bar). Result
  (run 3): v3 111 ms over idle vs v4 10 ms — SHIP.
- Re-run contract: gate21 16/16 and gate13 14/14 on the v3 default
  (identity untouched ⇒ DAX contract intact), gate9e fabric re-run
  (covers the 5% trickle-bar re-budget on the same run), gate2/gate4
  spot on v4.

## Risks

- **Identity skew between stores**: a v3 parent + v4 child (layered
  stores) holds entries keyed under both derivations — readable by
  construction (key-based lookups), but cross-store dedup of whole
  manifests is lost (chunk dedup is identity-agnostic and unaffected).
  Recorded; the version file makes the skew explicit and inspectable.
- **A splice bug is silent corruption of committed content** — mitigated
  by the T2 fresh-daemon oracle on every gate run and the red→green
  equivalence suite; the preconditions deliberately exclude every
  non-airtight, fuse-mutated, or length-odd shape to the old pass.
- **Conformance corpus gap**: if gen_corpus has no > 1 MiB file the C++
  lockstep is theoretical; §5 pins a corpus case either way so the
  chunked identity is never oracle-free.
- **blake3 body-hash cost**: hashing the manifest body is 32 B × count +
  12 B — microseconds at any realistic file size (4M chunks ⇒ 128 KiB of
  hashes per 4 GiB), non-risk, recorded for completeness.
