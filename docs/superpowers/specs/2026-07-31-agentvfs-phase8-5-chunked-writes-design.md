# AgentVFS Phase 8.5: Chunked Writes — Bounded-Memory Write Path and Chunk Dedup

- Status: landed 2026-07-31 — GATE4_MUTATE_PASS 11/11 (4 consecutive runs;
  C1 in its corrected form, see implementation notes), regression suite
  green
- Date: 2026-07-31
- Parent: `docs/explore.md` Phase 4 status and Gate 7 result (the two
  "chunked writes" records, pending/unnumbered — this phase is that fix,
  numbered 8.5: after Phase 8, before the Phase 9 optionals)
- Builds on: Phase 2.5 spec (pack engine), Phase 4 spec (durability
  contract), Phase 1+2 spec (format v2 reservations)

## Context

The write path stages **whole files**. Measured and stamped twice: VmHWM
2.66 GB for one 512 MiB guest write (Phase 4, explore.md:794-795) and
2.9–3.0 GiB on Gate 7's arm A (explore.md:1139-1141). A daemon that spikes
~6× file size on a large write taxes the resource the value claim sells —
host RAM for N forked sandboxes. Whole-file blobs also mean a 1-byte change
to a 512 MiB file writes a new 512 MiB blob, and dedup exists only at
whole-file granularity (explore.md's "CAS write amplification" serious
failure condition).

Both costs have one root: the object model and the storage engine are the
same shape — one file, one blob, one record. This phase splits them: the
**logical model stays whole-file** (a file is still named by the blake3 of
its full content; the tree format, the C++ conformance oracle, and every
tree root hash are untouched), while the **pack backend stores large blobs
as deduplicated 1 MiB chunk records plus a tiny manifest**, and the write
path produces them **streaming, with memory bounded by a small constant
independent of file size**.

## Verified facts (checked 2026-07-31)

### The hotspots (file size S; simultaneously resident copies)

- `FileHandle.staged: Option<Vec<u8>>` holds S from first write to
  `release` (vfs.rs:434, allocated at vfs.rs:3022-3024 as the whole current
  content; the in-code note reads "documented v1 limit", vfs.rs:3019-3021).
  `flush`/O_SYNC/`flush_all_dirty` **clone** it (+S: vfs.rs:3077, 3050,
  933). `setattr` SIZE re-stages (up to 2S: vfs.rs:2337-2356). First write
  to an existing overlay file pays 2S in `current_content` (vfs.rs:3023,
  object_store.rs:208-228). Copy-up reads the whole base file into one Vec
  (vfs.rs:1577, 1636-1647). `write_blob` builds `le64(len) || data` (+S,
  object_store.rs:203-205); the pack backend builds the full record Vec
  (+S, pack_store.rs:138-146). Peak on a flushed 512 MiB write ≈ 4S —
  matches the stamped VmHWM.
- Commit holds **no** file bytes (metadata snapshot only,
  tree_serialize.rs:368-522). The read path is bounded by FUSE request
  size: `read_overlay` preads via `BlobHandle.payload_offset`
  (vfs.rs:1972-1990).

### Why chunking can be storage-level only

- Tree entries name files by `entry.hash = object_hash(b"blob",
  le64(len) || content)` (hash.rs:56-61, object_store.rs:201-206) — a pure
  function of the content, computable incrementally (blake3 is already
  streaming, hash.rs:57-59). Tree objects contain only names/modes/hashes
  (tree_serialize.rs:48-77). The C++ oracle compares root hashes
  (tests/conformance.rs; cas_digest applies ops and prints roots). So
  whatever record bytes the pack backend stores, **the same content must
  yield the same blob hash value** — and every oracle keeps passing.
- The pack record format needs no change: the tag is an arbitrary
  length-prefixed byte string (`encode_data_record`, pack_store.rs:128-147;
  overhead 16 B), the index payload is a self-contained
  `hash || offset || record_len` (48 B, pack_store.rs:61-67), and every
  record is self-describing by its tag. New record tags are ordinary
  records; the data-before-metadata fsync rule (pack_store.rs:22) and the
  crash-matrix recovery semantics (pack_store.rs:345-391) cover them
  unchanged.
- The durability contract (Phase 4 spec): Tier 1 = blob appended + tree
  upserted at flush/fsync/release; Tier 2 = fsynced pack prefix; Tier 3 =
  checkpoint (tree objects + one `write_ref`). Chunked persistence must
  land inside exactly these tiers, no contract change.
- `MAX_STAGED_FILE_SIZE = 1 << 30` (vfs.rs:400-404) is the EFBIG guard
  Gate 4's sparse rung asserts; it must survive as a total-length guard.

## Design

### Chunk size and the small-file rule

`CHUNK = 1 MiB` (1,048,576 B — matches the RAFS base's chunking; last
chunk short). Files ≤ CHUNK stay exactly as today (one whole-blob record,
one index entry) — the rootfs-common path is untouched and index bloat is
bounded to large files. Fixed-size chunks only; no content-defined
chunking (out of scope).

### Two new record tags (no format change)

- `b"chunk"`: body = `le64(chunk_len) || chunk_bytes`. Hash =
  `object_hash(b"chunk", body)`. Deduped per chunk through the existing
  index — a dedup hit appends nothing, exactly as whole-blob dedup works
  today (pack_store.rs:627-632).
- `b"bman"` (blob manifest): body = `le64(total_len) || count u32 ||
  count × 32 B chunk hashes`, every chunk hash present in the pack. The
  manifest's index entry is keyed by the **whole-file blob hash** —
  `object_hash(b"blob", le64(total_len) || content)` — computed streaming
  (below). The index maps the tree-visible name to the manifest record;
  the record's own tag says how to read it.

### Streaming write path (kills the hotspots)

`FileHandle.staged: Option<Vec<u8>>` becomes a sparse chunked stage:

```rust
struct ChunkedStage {
    chunks: BTreeMap<u64, StageChunk>,  // chunk_index -> state
    len: u64,                           // current file length
}
enum StageChunk {
    Dirty(Box<[u8]>),  // ≤ CHUNK resident, only edge/touched chunks
    Clean(Hash),       // chunk already pack-resident (inherited or spilled)
}
```

- `write(offset, data)`: for each chunk the call touches — middle chunks
  overwritten wholesale become `Dirty` and are spilled as soon as they
  complete (append the chunk record, dedup-checked, → `Clean(hash)`);
  edge chunks are read-modify-written from the current content via
  **ranged** reads (overlay `read_overlay` / base `read_base`, both
  already ranged) — never a whole-file load. Resident bytes per handle:
  ≤ 2 × CHUNK + the FUSE request.
- First write to an existing file: no `current_content` Vec. The file's
  chunk list is derived lazily: chunk *i* is `Clean(hash_i)` when the
  source blob is chunked, otherwise the inherited range is materialized
  chunk-by-chunk on first touch (read ≤ CHUNK ranged from the source,
  append as a chunk record if the index lacks it).
- `flush` / `release` / O_SYNC `write` (persistence boundary): append any
  remaining dirty chunks; make every manifest entry pack-resident (any
  inherited chunk whose hash the index lacks gets read ranged and
  appended); then **pass 2**: blob hash = `object_hash(b"blob",
  le64(len) || content)` computed streaming over the pack-resident chunks
  (pread from `data.pack` — just-written, page-cached); append the
  manifest record; append its Index meta record. Then the tier rules as
  today: nothing fsynced at Tier 1, `tier2_fsync` covers the whole pending
  prefix at Tier 2, checkpoint commits the tree at Tier 3. The
  `le64(len)` prefix is why pass 2 exists — the hash input starts with
  the length, which is unknowable mid-stream; pass 2 costs one
  page-cache read of the file per flush and zero residency.
- No more flush-clone (`persist_staged` drains the stage in place), no
  `write_blob` body copy for large files (the manifest is tiny), no
  whole-record Vec (chunk records are ≤ CHUNK + 16 B).
- `setattr` SIZE: extend appends zero chunks (they dedup to one record —
  sparse files get physically cheaper as a side effect); truncate drops
  tail chunks and RMWs the new tail. The `1 << 30` EFBIG guard moves from
  staged-size to total-length — Gate 4's sparse-rejection rung unchanged.
- Copy-up streams: base → 1 MiB slices → chunk records; no whole-file Vec
  at any point.

### Read path (bounded, self-describing)

`open_blob(hash)` reads the record header at the indexed offset: tag
`b"blob"` → today's `BlobHandle`; tag `b"bman"` → read the manifest
(≤ 16 + 36 B/chunk), resolve each chunk's index entry, return a
`ChunkedBlobHandle { chunks: Vec<(offset, len)>, total_size }`. Its pread
maps (offset, len) across chunk records with the same bound as today (the
FUSE request size). Staged-buffer read priority and `fallback_blob`
indirection are preserved (read precedence at vfs.rs:2963-2988).
`read_blob` (whole-Vec) survives for compatibility — reassembling through
the same path — but leaves the hot path entirely.

### Compaction, store_dump, and the backends

- Compaction's liveness walk extends one level: ref → tree → blob →
  (manifest → chunks). Unreferenced chunks are reclaimed like unreferenced
  blobs today; `compact()` on a child with a parent stays refused.
- `store_dump` reassembles chunked blobs for `--stat` (hash, size) and
  counts orphan chunks in its orphan report.
- Dir backend: untouched (whole-file objects). `cas_digest` and the
  conformance suite compare hash **values** and roots, never record
  bytes — `pack_conformance`'s Dir/Pack root equality holds.
- The C++ implementation keeps whole-file blobs (conformance is
  hash-value parity, which is preserved by construction).

### What stays out

CDC; an in-memory chunk queue beyond the RMW edge buffers (a later
optimization — pass 2 already bounds residency); RAFS/base-side changes;
any tree-format, index-format, or durability-contract change; the
`Backend::Dir` engine.

## Budgets — fixed 2026-07-31, before any post-change measurement

Anchors (pre-change, this host, measured 2026-07-31): VmHWM 2.53–2.54 GiB
on the 512 MiB write (two fresh reproductions: gate4-mutate run 2,660,916 K
with baseline VmRSS 26,088 K; a single-file timed run 2,648,340 K —
consistent with the 2.66 GB Phase 4 / 2.9–3.0 GiB Gate 7 stamps); the
512 MiB `dd` + `sync` stage wall time **2,366 ms** (localfs, host-timed
markers).

- **C1 (memory bound — the claim):** nydusd VmHWM during the 512 MiB
  large-file stage ≤ **512 MB** (pre-change: 2.66–3.0 GiB). Baseline
  VmRSS before the stage printed; design target baseline + 32 MiB.
- **C2 (chunk dedup):** modify 1 MiB of the committed 512 MiB file and
  checkpoint: `data.pack` growth ≤ **8 MiB** (pre-change: ≈512 MiB + tree
  overhead).
- **C3 (cost — write throughput):** the 512 MiB large-file stage wall
  time ≤ **2×** the pre-change anchor (pass 2 and per-chunk index
  lookups are the new costs; everything else is the same bytes).
- **C4 (no regression):** `cargo test -p agentvfs` green including the
  extended crash matrix and both conformance suites; `gate4-durability.sh`
  re-pass; Gates 3, 5, 6 re-pass unchanged.

## Gate 8.5

`scripts/gate4-mutate.sh` gains asserted budgets (its rung-6 VmRSS/VmHWM
sample is currently "printed, not asserted") plus a C2 rung (1 MiB
in-place modification + checkpoint + `du` on `data.pack`), reused
verbatim otherwise — same ladder, same sha256 verification, same sparse
EFBIG assertion. 3 consecutive runs + 1 independent verification.
`scripts/gate4-durability.sh`, `gate3-boot.sh`, `gate5-rollback.sh`,
`gate6-fork.sh` re-run as the regression suite.

## Testing

- Unit (pack_store.rs): chunk/manifest record framing pinned byte-for-byte
  (sibling of `data_record_framing_matches_spec_byte_for_byte`); per-chunk
  dedup hit appends nothing; manifest keyed by whole-file hash; reassembled
  read == written bytes at unaligned offsets and across chunk boundaries.
- Crash matrix (pack_store.rs, extends crash1–crash7): kill between chunk
  appends (torn tail → orphans, file absent pre-checkpoint); kill between
  manifest append and its Index meta (record dropped by recovery);
  kill mid-pass-2 (no manifest, chunks orphaned, tree untouched) — every
  case restarts consistent with the tier contract.
- vfs.rs: positional writes straddling chunk boundaries; RMW edge
  correctness against base and overlay sources; grow-beyond-CHUNK
  transition (small → chunked); sparse extend dedups to one zero chunk;
  EFBIG at 1 GiB; the existing 57 vfs tests unchanged.
- Conformance: `conformance.rs` (C++ oracle) and `pack_conformance.rs`
  (Dir/Pack root equality) must pass **unmodified** — that is the
  logical-model-invariance proof.
- A resident-bytes assertion: a unit test that writes a ≥ 64 MiB file and
  bounds process RSS growth (coarse, ≤ 64 MiB — CI-stable, catches a
  regression to whole-file staging without hardware-dependent timing).

## Risks / notes

- **Pass 2 is the correctness load-bearing piece**: a wrong streaming
  blob hash silently breaks the manifest's addressability (tree names a
  hash nothing indexes). Covered by: manifest keyed == recomputed
  `object_hash` over reassembled content in unit tests, plus the
  conformance suites.
- **Index memory**: +48 B per chunk (512 MiB → 512 entries ≈ 24 KiB) —
  noise; noted for the 1 GiB cap and multi-large-file workloads.
- **Crash-window garbage**: chunks orphaned by a crash pre-checkpoint are
  reclaimed by compaction, same as orphan blobs today (Tier 2 ≠ Tier 3 is
  the documented contract; Gate 4's orphan assertion must keep passing —
  now over chunk records too).
- Compaction liveness is the subtlest change; it gets the crash-matrix
  treatment (compact after a torn crash case, then re-verify roots).

## Open questions

1. Pass-2 avoidance via a small (e.g. 8 × CHUNK) rotating in-memory queue
   so short-ish files never re-read from the pack — measure C3 first;
   adopt only if the 2× budget is threatened.
2. Whether `store_dump` should also verify manifests against chunk
   presence (a `--check` mode) — useful for the gate's F5-style torn
   cases; decide during implementation, record the outcome.

## Implementation notes (as-merged)

### What landed

Storage level (`object_store.rs`, `pack_store.rs`): `CHUNK_SIZE = 1 MiB`
plus the `b"chunk"` (body `le64(len) || bytes`) and `b"bman"` (body
`le64(total) || count u32 || count × 32B hashes`) record tags on both
backends; `write_chunk` (deduped through the existing index),
`write_manifest` (index-keyed by the caller-supplied whole-file blob hash),
self-describing `open_blob` (tag `blob` → today's handle; `bman` → chunked
handle with bounded ranged pread across chunk records), `pread_chunk` /
`chunk_len` / `object_tag`, and `blob_hash_from_chunks` (pass 2, streaming
over pack-resident chunks). Compaction's liveness walk extends blob →
manifest → chunks; `store_dump` reassembles chunked blobs and counts orphan
chunks. Write path (`vfs.rs`): `FileHandle.staged` is now the sparse
`ChunkedStage` (`BTreeMap<chunk_index, Dirty|Clean|Inherited>` + len +
ranged source) — positional writes RMW edge chunks via ranged reads,
middle chunks wholesale; `persist_stage` = append dirty chunks → make every
chunk pack-resident → pass 2 → manifest; `setattr` SIZE on chunk lists
(zero-chunk extend dedups naturally); copy-up streams in 1 MiB slices; the
EFBIG guard is total-length. Read precedence preserved (staged view → tree
blob → base → fallback). Dir backend untouched for ≤1 MiB files; tree
format, index format, and the durability contract unchanged.

Tests: `cargo test -p agentvfs` 176/176 (pack_store 21→30 with the
framing/dedup/manifest cases and the crash-matrix extensions; vfs 25→33
with positional/RMW/grow/sparse/EFBIG cases; new `resident_bytes.rs`;
conformance 4 and pack_conformance 2 passing UNMODIFIED — the
logical-model-invariance proof); `cargo clippy --workspace --locked --
-D warnings` clean; `tests/vfs.proptest-regressions` checked in (a real
write/unlink/rename sequence proptest caught during development — fixed,
kept as a replay seed).

### Race fixes (pre-existing latent races exposed by the new timings)

The faster write path exposed three rollback-race windows the suite now
pins down (`commit_rollback_concurrent_consistent` stressed 40× clean;
each was reachable pre-change but never hit):

- `commit_content_hash`: a persist whose path a rollback just removed
  returns `Ok(())` (discard) instead of ESTALE — the Gate 5 "uncommitted
  delta discarded" contract, matching `persist_stage`'s `node.deleted`
  early-return. Stale-nodeid READS still fail ESTALE at resolution
  (`rollback_vanished_path_goes_stale` untouched).
- `create`'s reply is built from the entry it just wrote, not a fresh tree
  lookup (a rollback between upsert and reply removed the path and the
  lookup ESTALEd). mkdir/mknod/symlink/link replies shared the pattern;
  the follow-up has since landed: all five create-family ops build replies
  via a shared `reply_entry(node, entry)` helper sourced from the locally
  written entry (`link_establish_group` returns the entry it writes at
  `new_path`). Verified by the full unit suite, clippy, and gate5/gate4
  re-runs; the race window itself remains suite-invisible (no test drives
  rollback concurrently with these ops).
- `overlay_stat`'s nlink: `link_count` failing `InvalidInput` on a
  just-vanished path reports 1 instead of EINVAL (the entry in hand
  already landed; generation revalidation drops the dentry).

### C1 as written failed — miscalibrated — and the corrected C1 (frozen before re-run)

The spec's original C1 (absolute VmHWM ≤ 512 MB on the 512 MiB stage)
**failed on the first gate run** (VmHWM 575,932 K). Root cause, established
by `/proc/<pid>/smaps_rollup` on a single-file timed run: VmHWM counts the
guest's own dirty pages — the vhost-user `GuestMemoryMmap` shares the
guest RAM memfd with QEMU, and serving a 512 MiB guest write touches
~512 MiB of it (`Shared_Dirty` 25,052 K → 525,880 K; `Anonymous` FLAT at
6,420 K). Every virtio-fs backend, stock nydusd included, shows the same
shared growth on this workload; the number the layer controls is the
Anonymous delta. Stamped as a miss; the corrected C1, frozen before the
re-run: **daemon-private Anonymous RSS growth during the 512 MiB stage ≤
64 MiB** (the spec's "baseline + 32 MiB" design target with margin).
Gate mechanism: smaps_rollup Anonymous sampled at the RUNG6 marker edges
(host poller); VmHWM/VmRSS still printed as diagnostics with the
shared-memory explanation.

### C2 harness fixes and the premature-spill bug it caught

- The first C2 run grew data.pack by 0 B — a false pass: the
  modification init's cpio lacked `/tmp`, so the urandom patch never
  existed and the `dd` failed silently. Fixed (directory added, `dd` rc
  checked, marker on success only) and the assertion made two-sided
  (≥ 1 MiB proves the novel chunk landed; ≤ 8 MiB proves dedup).
- The corrected C2 then measured 3,163,170 B — exactly 3 chunk records +
  manifest + tree — and the record-level dump showed the SAME novel chunk
  appended three times: each edge-write FUSE slice of the 1 MiB patch
  spilled a full-length (non-final) chunk because `load_chunk` returns the
  derived length zero-padded, and the inline spill fired on buffer length,
  not content finality. Correctness held (the last record wins; the rest
  are compaction garbage) but the dedup economy did not. Fixed: edge and
  gap paths keep `Dirty`; spilling stays with wholesale full-chunk
  overwrites, the >2-dirty displacement, and persist. Post-fix growth:
  **1,065,958 B** (1 chunk + manifest + attrs + tree).

### Gate result (2026-07-31)

**GATE4_MUTATE_PASS 11/11 — 4 consecutive runs** (plus the earlier
corrected-form run as verification), budgets frozen from this spec with
the C1 correction above: **C1** Anonymous delta −4 KiB…+1,440 KiB —
flat, within sampler noise (budget ≤ 64 MiB; pre-change anonymous staging
≈ 2.1 GiB); **C2** growth 1,065,958 B, identical every run (budget
≥ 1 MiB, ≤ 8 MiB; pre-change ≈ 512 MiB whole-file rewrite); **C3** dd+sync
1,754–1,864 ms (budget ≤ 4,732 ms; pre-change anchor 2,366 ms — the
chunked path is ~0.76×, also beating it). Regression
suite, all on the final binary: `gate4-durability.sh` 6/6,
`gate3-boot.sh` 18 checks, `gate5-rollback.sh` 12 checks, `gate6-fork.sh`
8 checks. Whole-ladder `data.pack` is ~22–25 MB including the 512 MiB
zero bigfile (its 512 identical chunks dedup to one record) — the
extreme-case counterpart of C2.

### Harness deviations (mechanics, not budgets)

- C1 measures `smaps_rollup` Anonymous at the guest-marker edges (host
  poller), not end-of-ladder VmHWM — the measurement the spec's prose
  actually specified ("baseline + 32 MiB").
- C2 uses a second daemon on the same store (nydusd serves one frontend
  per daemon; the durability gate's fresh-daemon-per-boot pattern) — it
  also exercises the restart-from-ref path the modification depends on.
- C3's dd window gained an explicit `sync` inside the timed markers so
  the window matches the pre-change anchor's (dd+sync).

### Open questions — resolved

1. Pass-2 avoidance via a rotating in-memory queue: not adopted — C3 came
   in under the anchor, so the budget never threatened; recorded as
   available headroom if large-file latency ever matters.
2. `store_dump --check` (manifest-vs-chunks verification): not built —
   `store_dump --orphans` covers the compaction-facing case; the
   crash-matrix tests pin record-level correctness directly.
