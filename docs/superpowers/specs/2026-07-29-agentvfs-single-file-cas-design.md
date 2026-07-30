# AgentVFS Single-File CAS: Pack Storage Engine

- Status: proposed
- Date: 2026-07-29
- Implements: `docs/explore.md` revision 3, decision 6 ("Single-File CAS") and
  Phase 2.5
- Builds on: `2026-07-28-agentvfs-rust-core-design.md` (Phase 1+2, complete)

## Context

The Phase 2 Rust core ported the C++ file-per-object CAS verbatim: objects are
individual files under `objects/<2-hex-shard>/<64-hex>`, refs are files under
`refs/`, durability is a per-object fdatasync plus shard-dir fsync at
checkpoint. That layout was the right conformance target — it lets Gate 1
compare the Rust and C++ implementations byte-for-byte — but it is the wrong
shape for the sandbox workload, for the reasons revision 3 recorded: branch,
fork, and rollback should be offset records, not directory operations; one
append-only data file plus one append-only metadata file is the RAFS/overlaybd/
git-pack shape that everything else in this design already uses.

This spec defines the **pack backend**: a second storage engine behind the same
`ObjectStore` API. The directory backend stays — it is the C++ parity target
and the Gate 1 oracle — and the pack backend is what the daemon runs.

Refinement of the revision-3 text: explore.md says the metadata file holds
"the hash → (offset, len) index, tree objects, and branch-head records." The
design below stores **all objects (trees included) in the data file**; the
metadata file holds only index records and branch-head records. One read path,
uniform framing, and tree dedup for free. The metadata file still *describes*
every tree through the index, which is what the text intended.

## Goals

1. One append-only data file (`data.pack`) and one append-only metadata file
   (`meta.log`) per store.
2. Commit, rollback, and fork are O(1): a branch head is a record, not a tree
   walk or a refs-directory mutation.
3. Crash recovery needs no journal replay: one ordering rule (data fsync
   before metadata fsync), records self-validate, recovery truncates to the
   last consistent prefix.
4. The public `ObjectStore` API is unchanged; existing callers and the Gate 1
   conformance suite run against the directory backend untouched.
5. The pack backend passes the same tree-hash conformance oracle: ingest the
   same source tree through both backends, get the same root hash. (Tree
   hashes are storage-layout-independent by construction.)

## Non-Goals

- The `FileSystem`/inode-table work (Phase 3).
- Online compaction with concurrent readers (v1 compaction is quiesced).
- Chunk addressing within blobs (format v2 reserves space; whole-file blobs
  remain). The pack layout does not preclude it.
- Multi-process writers. One backend process per store, as today.
- Changing the on-disk directory backend. It stays byte-identical for C++
  parity.

## Assumptions

- `object_hash(tag, body)` = blake3 is the content identity in both backends;
  object *bytes* (tag ‖ body) are identical across backends — only placement
  differs.
- Single writer: the daemon process owns the store; intra-process concurrency
  is handled by the same pending-set mutex discipline as the directory
  backend.
- The existing durability contract is preserved: writes are volatile until
  checkpoint; a crash may lose everything since the last successful
  checkpoint, never more.

## Current state

`src/agentvfs/src/object_store.rs` (866 lines) exposes, and the pack backend
must preserve:

- constructors: `ObjectStore::new(root)`, `init_layout()`;
- objects: `write_blob` / `read_blob` / `open_blob` / `blob_payload_size`,
  `write_tree` / `read_tree`, `write_attrs` / `read_attrs`, `object_exists`;
- durability: `drain_pending`, `restore_pending`, `pending_snapshot`,
  `fsync_pending`;
- GC support: `remove_object_if_older_than`, `for_each_object`,
  `clear_size_cache`;
- diagnostics: `object_path`.

Not yet ported to Rust (they live in the C++ ctl layer): refs, commit,
checkpoint, gc. The pack backend therefore adds a small **refs API** that both
backends implement (below), giving Phase 5's branch verbs a home without
waiting for a full ctl port.

`BlobHandle { file, payload_size }` has no external consumers yet. It gains a
third field, `payload_offset: u64` — `BLOB_PAYLOAD_OFFSET` (12) for the
directory backend, the record's payload start for the pack backend. Do it now,
while it is free.

## Design

### Files

```text
<root>/
  version        # "1\n" = directory layout (exists), "2\n" = pack layout
  data.pack      # append-only object records
  meta.log       # append-only index + branch-head records
```

`init_layout` on a pack store creates the two files with their magics if
absent and validates them if present. A `version` file naming the other layout
is an error — a store root is exactly one layout. Both files begin with an
8-byte magic: data.pack `avpdata1`, meta.log `avpmeta1`. The magic region
(byte 0..8) is the immutable anchor for all offsets.

### Object identity is unchanged

An object is still `tag ‖ body`, hashed as blake3(`tag ‖ body`), tags
`blob`/`tree`/`attrs`, blob bodies still `le64(len) ‖ payload`. The
conformance oracle (`cas-digest`, the C++ reader, the proptest fixpoints)
therefore applies to the pack backend without modification.

### data.pack records

```text
offset  field
0       magic "AVD1"                (4)
4       payload_len  u32 LE         -- bytes of (tag_len ‖ tag ‖ body)
8       tag_len      u8
9       tag          (tag_len bytes)
        body         (payload_len − 1 − tag_len bytes)
9+payload_len  checksum u64 LE      -- blake3(all preceding record bytes)[..8]
record_len = 4 + 4 + payload_len + 8
```

Records are self-framing and self-validating: a tail scan can find the last
complete record without the metadata file (salvage path), and the checksum
detects torn appends without a new crate dependency (blake3 is already the
store's hash; its first 8 bytes serve as the record checksum).

### meta.log records

Common envelope:

```text
0       kind         u8             -- 1 = Index, 2 = Head
1       payload_len  u32 LE
5       payload
5+payload_len  checksum u64 LE      -- blake3(kind ‖ len ‖ payload)[..8]
```

Index payload (48 bytes): `hash(32) ‖ offset u64 LE ‖ record_len u64 LE`.

Head payload: `name_len u16 LE ‖ name ‖ root_hash(32) ‖ seqno u64 LE ‖
data_sync_offset u64 LE`.

- A **branch** is the latest Head record for a name. Fork = append a Head
  naming the same root hash under a new name. Rollback = append a Head naming
  an older root hash under the same name (higher seqno wins). Nothing is ever
  rewritten.
- `data_sync_offset` in a Head is the data.pack extent that was fsynced
  immediately before the Head was appended — the anchor recovery trusts.

### Write path

Single writer, one mutex serializing appends (the existing pending mutex):

1. Compute `hash = object_hash(tag, body)`. If the in-memory index has it —
   dedup hit, return (the adoption-equivalent; no append, no mtime games).
2. Append the data record to data.pack. **No fsync.**
3. Append the Index record to meta.log. **No fsync.**
4. Insert hash → (offset, record_len) into the in-memory index; mark the hash
   pending.

Eager index appends (step 3) keep meta.log a complete prefix log: everything
recoverable is described by the log; the only question after a crash is where
the valid prefix ends.

### Checkpoint (the fsync ordering rule)

`fsync_pending(hashes)` — subset semantics preserved, whole-file cost:

1. `data.pack.sync_data()`;
2. `meta.log.sync_data()`;
3. erase exactly `hashes` from the pending set.

Whole-file fsync covers every append so far, hence any requested subset. The
ordering rule — **data before metadata, never the reverse** — is the entire
durability contract: an Index record visible after recovery implies its data
record was fsynced first. (Head records are appended by the refs API /
checkpoint caller and are covered by the next meta fsync; a checkpoint that
crashes between steps 1 and 2 leaves the ref at its previous value, exactly
the C++ semantics.)

### Recovery (open path)

Offsets are monotonic: data appends and their Index records are issued in the
same order, so Index records have non-decreasing `offset + record_len`. That
makes the consistent state a *prefix* of each file.

1. Validate file magics. Scan meta.log envelope-by-envelope to the last record
   with a valid length+checksum → meta extent `M1`. (A torn or garbage tail
   stops the scan at the first bad record.)
2. Find the last Head in `[0, M1)`; its `data_sync_offset` is the trusted data
   anchor `D0` (default 8 — just the magic — if no Head exists).
3. Scan data.pack records forward **from the magic** (offset 8), validating
   framing + checksum, to the last complete record → data extent `D1`. From
   `D0` on, the first incomplete or invalid record ends the prefix; an invalid
   record *before* `D0` is corruption inside the fsynced region — the ordering
   rule was violated by the storage stack — and recovery refuses to open
   (`Corrupt`). (An earlier draft scanned from `D0` and trusted `[0, D0)`
   unread; that cannot detect pre-anchor corruption, which the crash matrix
   requires. Open is O(file size), the same order as the meta.log scan.)
4. Keep the longest prefix of meta records in which every Index record has
   `offset + record_len ≤ D1`; truncate meta.log to that prefix. (Heads are
   position-independent — latest per name within the kept prefix wins.)
5. Truncate data.pack to `D1`. Bytes beyond are unreferenced crash garbage.

Postconditions: every index entry points at a checksum-valid record; every
Head names objects the index can resolve or that a tree walk reports missing
verbatim (the existing `CasError::Missing` contract); the store opens in
exactly the state of some prefix of its history. Full content re-verification
(re-hash every object) is a separate offline `verify` tool, not the open path.

### Reads

Index lookup → `pread` at `offset` → validate tag and lengths (same rigor as
the directory backend, which checks the tag, not the hash). The in-memory
index is rebuilt at open from the kept meta prefix; the blob size cache
(bounded, clear-on-full, errors never cached) is preserved unchanged.

`open_blob` returns `BlobHandle { file: <a read fd for data.pack>,
payload_size, payload_offset: record_payload_start }`. Callers seek to
`payload_offset` and read `payload_size` bytes — the same discipline the
directory backend requires with `payload_offset = 12`.

### Refs API (new, both backends)

```rust
fn read_ref(&self, name: &str) -> Result<Option<Hash>>;
fn write_ref(&self, name: &str, hash: &Hash) -> Result<()>;   // durable per backend rules
fn list_refs(&self) -> Result<Vec<(String, Hash)>>;
```

- Directory backend: `refs/<name>` files containing 64 lowercase hex chars,
  written tmp-then-rename — the C++ layout, so the C++ ctl tools read what the
  Rust daemon writes.
- Pack backend: Head records; `write_ref` appends (seqno = previous for name +
  1) and fsyncs meta.log (after a data fsync if any object is pending — the
  ordering rule applies to refs too). A branch head is always durable when
  `write_ref` returns Ok: that is what makes rollback and fork O(1) and safe.

Ref names: `[A-Za-z0-9._/-]+`, no `..`, max 128 bytes — validated in both
backends.

### GC = compaction

`remove_object_if_older_than` returns `Ok(false)` on the pack backend (there
is nothing age-fenceable); reclaim is `compact()`:

1. Precondition: quiesced store, pending set empty (run right after a
   checkpoint).
2. Mark: roots = all Head root hashes; walk v2 trees with the existing
   `deserialize_tree_entries`, following blob/tree/attrs hashes — the same
   root set and walk semantics as the C++ gc.
3. Copy reachable objects, in original append order, to `data.pack.new` /
   `meta.log.new` (fresh offsets, fresh index records, Heads replayed last).
4. fsync both new files; `rename` swap; fsync the root dir; rebuild the
   in-memory index.

Offline and quiesced for v1; concurrent-reader compaction is a later
optimization if Phase 7 asks for it.

### Dispatch

`ObjectStore` keeps its name and every signature; internally:

```rust
enum Backend { Dir(..), Pack(PackStore) }
```

- `ObjectStore::new(root)` + `init_layout()` — directory layout, unchanged.
- `ObjectStore::new_pack(root)` + `init_layout()` — pack layout.
- `object_path` returns the file that contains the object: the shard path for
  Dir, `data.pack` for Pack (diagnostics only; tests that read object files
  directly are Dir-gated).
- All durability/GC methods behave per the tables above; no signature changes.

## Error handling

Same taxonomy (`CasError`): io failures → `Io`; present-but-malformed records
(bad magic, bad checksum at open *within* the trusted region, tag mismatch) →
`Corrupt`; genuinely absent objects → `Missing` with the verbatim
`"tree object missing: "` prefix the C++ control plane matches on. Recovery
never errors on a torn tail — tearing is the expected crash signature; it
truncates. Recovery *does* error on corruption inside the trusted region
(before the last Head anchor): that means the fsync contract was violated by
the storage stack, and continuing would invent state.

## Testing

Unit (pure Rust, no C++):

- record encode/decode round-trips, including 0-length bodies and 5-byte tags;
- write/read/exists/size parity with the directory backend across a fixed
  corpus;
- dedup: same content twice → one append, no new pending entry;
- refs: write/read/list, rollback (re-point to older root), fork (two names,
  one root), name validation;
- `fsync_pending` subset semantics;
- compaction drops unreachable objects and preserves every reachable one
  (walk-compare before/after).

Crash matrix (direct file manipulation, then reopen):

1. torn meta tail (partial envelope) → truncated, store consistent;
2. meta Index beyond data extent → record dropped, data truncated;
3. torn data record in the unsynced window → tail truncated, prior prefix
   intact;
4. garbage appended after a valid prefix in either file → ignored and
   truncated;
5. truncated-to-empty files (magic intact) → empty store opens;
6. crash between data-fsync and meta-fsync at checkpoint → objects present,
   ref at previous value;
7. corruption *before* the last Head anchor → `Corrupt`, refuse to open.

Conformance:

- the entire existing suite (Gate 1 oracles, proptest fixpoints, rafs_smoke,
  rootfs round-trip) keeps passing against the directory backend untouched;
- new: ingest the same fixture tree through both backends → identical root
  hash, and the C++ `cas-digest` agrees — the storage-layout-independence
  claim, tested rather than asserted;
- proptest: random op sequences (write/commit/rollback/fork/compact) against
  pack, model-checked against an in-memory oracle.

## Repository layout

```text
src/agentvfs/src/
  object_store.rs    # enum dispatch; BlobHandle.payload_offset; refs API
  pack_store.rs      # the pack backend (records, recovery, compaction)
src/agentvfs/tests/
  pack_store.rs      # unit + crash-matrix tests
  pack_conformance.rs# dual-backend root-hash equality
```

## Phase 2.5 exit criteria

- `cargo test -p agentvfs` green with zero changes to existing tests;
- pack backend passes the crash matrix and the dual-backend conformance test;
- commit, rollback, fork measured as O(1) operations (no directory walks) in a
  microbenchmark committed under `tests/` or `benches/`;
- `docs/explore.md` Phase 2.5 deliverable line updated to point at the merged
  code.

## Sequencing and risk

This lands before Phase 3: the resolution layer and the Phase 4 durability
contract are written against the pack engine's append/fsync ordering. The main
risks, in order:

1. **Recovery-prefix bugs** — the monotonic-offset argument is simple but the
   edge cases (torn envelope vs. torn data, interleaved Heads) are not;
   mitigated by the crash matrix being exhaustive about *where* files are cut.
2. **API leakage** — `object_path` and GC methods that assume file-per-object;
   mitigated by the explicit per-method mapping table above.
3. **Scope creep into refs/commit** — the refs API is deliberately minimal;
   the full C++ ctl port (checkpoint orchestration, branch policies) is not
   part of this phase.

## Open questions

1. fsync-per-write as an opt-in "paranoid" mode for the daemon? Deferred —
   the checkpoint model matches the C++ contract; Phase 4's durability
   contract decides if a stronger mode is needed.
2. Should compaction preserve append order (chosen: yes) or sort by hash
   (better read locality for trees)? Revisit with Phase 7 numbers.
