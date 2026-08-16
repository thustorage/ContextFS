# Phase 20 — CAS seekable compression (spikes + decision cell)

Date: 2026-08-15. Status: SCOPED — pending owner review of this spec. No
code yet.

Parent records: explore.md "External technique survey — overlaybd portable
wins" (2026-08-15 — this is portable-win candidate #1); single-file CAS
spec 2026-07-29 (pack format this encodes into); Phase 8.5 (chunked
writes; the tag-addition precedent); Phase 9a (mem.pack); Phase 14 (AVT2
`format`-marker compat precedent); baselines-config.md §4g (matrix stays
non-DAX), §4k–§4m (the latency line is closed on the fs side — this phase
moves BYTES: store, wire, mem.pack — not step wall).

## 0. What this changes, and why that is legitimate

The overlaybd survey's one real gap finding: the agentvfs object store
keeps raw chunks (no compressor anywhere in `src/agentvfs`; every test
blobcache config `compressed:false`). Overlaybd's ZFile lesson: compress
in small, independently addressable units, so a random read fetches and
decompresses only the relevant unit, and smaller transfer often beats
uncompressed latency.

This phase changes **on-disk record encoding only**. Content identity
stays keyed on plaintext hashes; checkpoint/rollback/fork stay offset
records; every change rides the Phase 8.5 precedent (new ordinary record
tags in a tag-agnostic format). Compression is opt-in at store creation;
default stays off (Phase 17 reducer precedent). It is NOT a latency
lever — §4k–§4m closed that line. The claimed wins are the recorded
store metric, the dragonfly cross-host fetch bytes (Gates 8/9.5/9e), and
mem.pack size.

## Goal

Measure, then decide:

1. **20-S0 (host-only spike)**: compression ratio + CPU cost on real CAS
   and mem.pack content. Kills the phase early if the bytes don't move.
2. **20-S1 (serve-path decision cell)**: step-wall A/B on the §4k config
   to prove the first-touch read path doesn't regress (decompression
   adds CPU to the measured-hot path).
3. **20-S2 (wire-bytes cell)**: cross-host gate re-run; the fetched
   extents should shrink by ≈ the store ratio.

Full landing (format enablement beyond spike harnesses) is funded only
by S0+S1 passing — the 19-S2/19-D funding rule.

## Scoping verdict (what exists, what's missing)

Exists:

- **A tag-agnostic record format with a sanctioned extension path.**
  data.pack records self-frame (`"AVD1" ‖ len ‖ tag_len ‖ tag ‖ body ‖
  checksum`); Phase 8.5 added `chunk`/`bman` as ordinary tags. The
  recovery scan validates magic + blake3 checksum only
  (`scan_data_record`, pack_store.rs:339) — new tags pass recovery with
  zero scan changes.
- **A clean old-binary gate.** Open refuses any store whose `version`
  file ≠ `"2\n"` with an explicit error (pack_store.rs:832-845, 909-915,
  1756-1760) — a `"3\n"` store fails closed, never mis-truncates.
- **Compressors already in-tree.** lz4 1.28.1 and zstd 0.11.2 sit in
  Cargo.lock via the vendored nydus utils crate
  (`src/vendor/nydus/utils/Cargo.toml`); a direct dep in
  `src/agentvfs/Cargo.toml` adds no new external code.
- **One write funnel.** Both halves append through `write_record`
  (MemStore included — mem pages are 4 KiB `chunk` records,
  memsnap.rs:907-912), so one encode point covers data.pack and
  mem.pack.
- **Fixtures with real content**: fsdig8/pytest-5631 dig trees (fs
  half), gate11/12 memsnap fixtures (mem half).

Missing (this phase builds, spike-grade):

- Any compressor wiring at the encode point; c-tag decode at every read
  site (`read_object_from` callers, `pread_chunk`, memsnap readers,
  store_dump, cas_digest, ingest).
- The unit-table body layout (below).
- Any ratio/CPU benchmark harness.

## Design

### 1. Record encoding — identity stays plaintext

New tags `b"cblob"` / `b"cchunk"`, one per existing plaintext tag:

```text
c-record body = le64(plain_len) ‖ u8 algo ‖ u8 unit_shift ‖
                le16 unit_count ‖ (unit_count+1) × le32 c_offsets ‖
                compressed units concatenated
```

- **Identity rule**: the index key is `object_hash(plain_tag,
  plain_body)` — computed BEFORE compression at the encode point.
  Manifests (`bman`) keep listing plaintext chunk hashes; the
  zero-chunk path, `size_cache`, dedup-on-write, and the cross-host key
  space are all unchanged. A c-record is a storage encoding of a
  plaintext object, never a new object.
- **Seekability (the ZFile property)**: units compress independently;
  `pread_chunk(hash, off, buf)` locates the covering unit(s) via
  `c_offsets` and decompresses only those. No whole-chunk decompress on
  the hot path. `unit_plain_shift` candidates: 17 (128 KiB, 8 units per
  1 MiB chunk, matches typical FUSE max_read) vs 16 (64 KiB) — A/B in
  S1.
- **mem.pack**: pages are 4 KiB single-unit records; the unit table is
  elided when `unit_count == 1` (body = le64 ‖ algo ‖ shift ‖ 0x0001 ‖
  one le32 ‖ unit). Same code path, no memsnap format change.
- **Per-record algo byte**: 1 = lz4, 2 = zstd. The store mixes freely;
  the choice is an encode-time policy (store-open flag), not a format
  fork. Candidates: lz4 for the fs half, zstd-3 for mem pages — S0
  measures both on both.
- **Incompressible fallback**: if compressed ≥ plaintext, emit the plain
  tag. Mixed plain/compressed records in one store are legal forever;
  readers handle both. S0 records the fallback rate (build trees carry
  already-compressed artifacts).

### 2. Write path

Compression lives inside the pack append (the `encode_data_record`
callers), gated by the store-open flag. The hash is computed over the
plaintext body first; compression is attempted second; the record gets
the c-tag only on a win. No `ObjectStore`/`MemStore` API change; the
pending-mutex serialization and fsync ordering contract
(data.pack before meta.log) are untouched.

### 3. Read path

`read_object_from` gains c-tag decode at each call site (blob open,
`pread_chunk`, bman-adjacent blob reads, memsnap manifest/page readers,
store_dump, cas_digest, ingest). Range reads decompress covering units
only. A decompressed-unit LRU is a pre-registered S1 decision: add it
only if the census shows repeat-decompress of the same unit (sequential
128 KiB FUSE reads through one 1 MiB chunk are the suspect pattern).

### 4. Compat and migration

Store creation with compression writes `version = "3\n"`; old binaries
refuse at open via the existing version gate (clean error, no scan).
No in-place migration of v2 stores — compression is chosen at sandbox
creation (the Phase 14 wholesale-mint precedent: format choice is a
store property; rollback across the format boundary unsupported and
recorded). Default stays `"2\n"`/uncompressed.

### 5. Durability and recovery

Unchanged by construction: the record checksum already covers stored
(compressed) bytes; the scan is tag-agnostic; Index envelopes still
carry (plaintext hash, offset, record_len); a torn tail stays the only
expected crash signature. S1 must demonstrate one kill-during-append
recovery on a compressed store (the gate2/4 durability shape).

### 6. Cross-host fetch

Superseded by the 20-S2 re-scoping (below): the FS bundle (raw pack
files) carries compressed bytes for free; the mem fetch artifact does
NOT (export re-serializes plain; fetch offsets assume fixed-length
records). Artifact-v2 is the sketched follow-up. Either way, ingest
integrity on the mem path is: parse framing + checksum, decode if a
c-record, verify identity by plaintext re-hash, and let the local encode
point re-store (`adopt`, landed).

### 7. DAX relationship (correcting the survey bullet)

Pack-embedded records were never per-file DAX-able; §4g's non-DAX
matrix concerns the nydus base blobcache (`--compressor none` for raw
blob bytes), which this phase does not touch. The only thing forfeited
is a hypothetical future per-record DAX — recorded, not gating.

## Correctness invariants

- Plaintext identity: two stores (compressed / not) built from the same
  writes index byte-identical hash sets and manifests.
- v2 stores open and append exactly as today (default off).
- A mixed store reads every record it writes, across checkpoint,
  rollback, fork (child layered store reads parent c-records through
  the same decode), kill-during-append recovery, and compact.
- The spikes change no committed semantics, no defaults, no contracts —
  hence no sign-off gate for S0–S2 (17-F1 precedent); the owner review
  gate is THIS SPEC.

## Non-goals

- No compression of the nydus base / blobcache side.
- No recompression rewrite of existing stores; no format unification of
  the C++ `src/cas` product (out of scope — the explore-branch line is
  the Rust crate).
- No latency claim. If S1 shows a step-wall win, it is recorded as a
  bonus, not the bar.
- No decompressed-unit cache unless S1's census justifies it.

## Spikes

### 20-S0 — ratio + CPU (host-only; kills the phase early)

Compress offline: (a) the fs-half CAS content of a fsdig8/pytest-5631
dig store, (b) a gate11/12 mem.pack. Both lz4 and zstd-3, both unit
shifts. Record: store bytes reduction per half, fallback rate, compress
/ decompress throughput per core. **Kill bar: fs-half reduction <25%
AND mem-half reduction <25%** — below that, neither the store metric nor
the wire bytes justify a format generation.

### 20-S1 — serve-path decision cell

fsdig8__pytest-5631 linear, 3+3 interleaved, §4k config, A/B against a
compressed store. Primary: pytest-step wall. **Kill bar: step median
regression beyond the §4f noise band** (decompression sits on the
measured-hot first-touch read path; the perf line closed at 16.2 s and
this phase may not reopen it). Secondary: read-path CPU per op
(census), unit-shift A/B on one arm each, the repeat-decompress census
for the LRU decision, one kill-during-append recovery cell.

### 20-S2 — wire bytes (RE-SCOPED 2026-08-15 from code inspection)

Original premise ("transfer carries stored record extents, so wire bytes
shrink for free") is half-true, measured by reading the fetch code:

- **FS half: free.** Gate 8's cross-host bundle is a raw file copy
  (version + data.pack + meta.log) — a v3 store's bundle IS the
  compressed content. No work.
- **Mem half: NOT free.** The fetch artifact is re-serialized from
  (tag, body) (`export_artifact` reads via the decoding `read_record` and
  re-encodes plain), and the fetch arithmetic assumes fixed 4126-byte
  chunk records in six places (`CHUNK_RECORD_LEN` offsets in
  fetch_snapshot's run coalescing and memserve's FetchingChunks index).
  Wire savings need an artifact-v2: verbatim c-records + a lengths table
  (le32 per record, read with the prefix — offsets stay cumulative-sum
  arithmetic, run coalescing unchanged). ~1 format block + the 9.5/9.7/9e
  gates re-run against it. Correctness today is unaffected: from a v3
  store, export yields a plaintext artifact and adopt's c-decode simply
  never fires — cross-host works with zero wire change.

**Ship bar (unchanged): wire-bytes reduction ≥ 0.8 × the S0 store
reduction** (manifests/trees stay uncompressed, so the wire can't shrink
by the full ratio). Artifact-v2 is the funded follow-up if a product
needs the mem-half wire win; the FS bundle win rides along with S1.

## Records plan

- baselines-config.md **§4n**: S0 ratio/CPU table, S1 walls + census,
  S2 byte counts, the verdict, quoted bars either way (refutations are
  records too).
- explore.md: the portable-wins bullet gains this spec's name; SCOPED →
  LANDED line on the Expected Progression ladder.
- This spec gains an Outcome section.

## Open questions

- ~~Does every `read_object_from` call site tolerate a c-tag~~ RESOLVED by
  the S1 census + implementation: c-decode lives at exactly four points —
  `read_object_from` (whole-record reads: trees ride it uncompressed,
  MemStore::read_record gets it free), `open_blob`'s cblob arm (decodes at
  open into `BlobHandle.decoded`), `pread_chunk`'s cchunk arm (ranged unit
  decode, content offsets shifted past the body's le64 prefix), and
  memsnap's `adopt` (cross-host ingest: decode → plaintext-hash verify →
  the local encode point re-encodes). store_dump/cas_digest ride
  open_blob/pread and needed nothing. ingest.rs never touches CAS records.
- ~~Fallback hashing subtlety~~ RESOLVED: the dedup index is consulted
  before the encoding choice in both write funnels (`write_object`,
  `write_record_hashed`), and the key is the plaintext hash either way —
  a re-write of already-stored content is a hit in any encoding mix.
- zstd level for mem pages: 3 chosen by S0 (mem −92.0%); the curve can
  still be re-measured against a real guest image at S2.

## S1 implementation status (landed 2026-08-15; the dig A/B is NOT run)

Code landed behind the version gate, default off: a store is created as
"3\n" (compressed) only with `AGENTVFS_STORE_ZSTD` set at creation; "2\n"
stores never gain c-records; old binaries refuse "3\n" at open. Encode
points: `PackStore::write_object` and `MemStore::write_record_hashed`
(post-dedup, plaintext-hash-keyed). Format as §1 with u8 unit_shift and a
uniform (unit_count+1) table — the unit_count==1 elision was dropped
(uniform parse; +8 B on 4 KiB mem pages). v1 encodes zstd-3 only; the
lz4 algo byte is reserved (decode = Unsupported). `object_tag` reports
the plaintext tag so store_dump diagnostics stay meaningful. Tests:
`tests/compressed_store.rs` (7: version gate, cblob/cchunk round-trips
incl. cross-chunk-boundary pread, incompressible fallback, v2/v3 identity
equality, reopen + read-only open, layered-fork parent decode, MemStore
round-trip + recovery reopen) + 4 codec unit tests; full suite 359/359
green. Bug found by the tests: the cchunk arm must translate content
offsets past the body's le64 prefix (the plain path's contract) — fixed
before landing. Still pending, per the funding rule: the 20-S1 §4k dig
A/B (kill bar: step regression past the §4f band; needs an idle host),
one kill-during-append recovery cell on a compressed store (the scan is
tag-agnostic by construction, but the cell is pre-registered and owes a
run), and 20-S2 wire bytes. gate9d's r4 pin needs a stamped re-pin
(348 → 359) per the §5 file-header convention.

## Outcome (20-S0 landed 2026-08-15; baselines-config.md §4n)

**20-S0 PASSES — both halves clear the 25% kill bar; 20-S1 is next.**
Harness: `scripts/spike/s0-cas-ratio.py` (lz4/zstd at the Cargo.lock-
pinned algorithm versions, Python driver; transcripts
`target/tmp/s0-fs.txt` / `s0-mem.txt`).

- **fs half** (the real fsdig8 rootfs: 52,326 files, 3,010 MB plain,
  1 MiB store chunking): 128 KiB units — lz4 **−45.0%**, zstd-3
  **−57.4%**; 64 KiB units within 0.3 pt → **128 KiB picked** (8 units
  per chunk, matches FUSE max_read; the 64 KiB variant buys nothing).
  Fallback 9.1% of units (ratios net of fallback). Throughput/core:
  lz4 ~1.4 GB/s comp / ~6.5 GB/s decomp; zstd-3 ~0.69 / ~2.3 GB/s —
  decomp is 6–18× the dig's ~360 MB/step read rate; CPU headroom for
  S1's no-regression bar exists on paper.
- **mem half** (150 MB real python3.12 anonymous working set,
  37,439 non-zero 4 KiB pages; zero pages 2.1% — already the dedup
  win): lz4 **−85.0%**, zstd-3 **−92.0%**, 0% fallback. Caveat: no
  guest RAM image survives the dig rigs, so this is a process-memory
  proxy of the dig's workload class; guest page-cache pages (absent
  here) compress at the fs-half ratio. A full-image re-measure rides
  S2's gate re-run if S1 ships.
- **Compressor pick going into S1**: zstd-3 on both halves (fs −57%
  vs −45%; decomp 2.3 GB/s is ample; one codec keeps the read path
  simple). lz4 stays encoded in the algo byte as the latency fallback.
- Open-question resolution from S0's harness: the write path must
  consult the dedup index BEFORE choosing an encoding (an
  incompressible chunk re-write must hit the existing plain record) —
  carried into the S1 implementation notes.
- Funding rule unchanged: S1 (serve-path A/B, kill on step regression
  past the §4f band) + S2 (gate9.5/9e wire bytes, ship ≥ 0.8 × store
  reduction) decide landing. Default stays off.

## Outcome — 20-S1 dig (landed 2026-08-15; baselines-config.md §4n)

**S1 PASSES the pre-registered kill bar and SHIPS gated-off; the dig
surfaced one non-fatal cost on the baseline-snapshot dump.**
`compress-ab.sh`, fsdig8 3+3 interleaved, both arms = the §4k config
(defer-fsync 50 ms + attrs memo + census), on-arm + `AGENTVFS_STORE_ZSTD=1`
(`out/p20-compress-ab`). rc clean 6/6, completeness 6/6, op counts
identical (~153.5k/step) — semantics unchanged.

- **PRIMARY (kill bar): pytest step 16.53 vs 16.18 s median (+2.2%) —
  inside the §4f band** (the off-arm's own spread 16.15–17.43 exceeds
  the between-arm delta); exec-step totals 19.8 vs 19.3 s; Σserve 2.64
  vs 2.49 s median — the serve path absorbs decompression, as S0's
  6–18× headroom predicted. NOT KILLED.
- **The byte win realized on real dig RAM: per-checkpoint store delta
  643/672/709/737 MB (on) vs 2,636/2,690/2,756/2,795 MB (off) ≈ −74%.**
  Below S0's −92% proxy because real guest RAM carries incompressible
  page-cache content — recorded as the honest number.
- **The cost: c1 (the 4 GiB baseline snapshot) dump 32.5 vs 10.3 s
  (+22.2 s); c2–c4 diffs neutral (7.7–8.3 s both arms); guest-facing
  verb latency neutral (1.27–1.32 s both arms; one on-arm outlier at
  2.65 s).** Whole-run 95.4 vs 71.0 s = entirely the c1 dump. Suspect
  (recorded, not root-caused): baseline-split compression is serialized
  on the single writer thread (~118 MB/s effective, far under zstd-3's
  S0 rate — the write pipeline alternates compress + append). Levers,
  either unfunded: move compression onto the Phase-11 hasher threads,
  or lz4-for-mem via the algo byte (S0: 2.6 GB/s comp, −85% mem).
- Coverage caveat: the dig is read-mostly on the RAFS-served base tree
  (uncompressed by design), so compressed-record reads on the hot path
  are the per-step writes (~1.4 MB/step) — cblob/cchunk read-path
  correctness is carried by the unit/integration cells, and a
  write-heavy dig would be the stronger fs-read A/B.
- **20-S2 stays re-scoped and unfunded** (FS bundle free; mem artifact
  needs artifact-v2).
- gate9d r4 re-pinned 348 → 361 (stamped-commit convention: the file
  edit is in, the commit is the owner's).

## Outcome — 20-F1 follow-on (landed 2026-08-15; §4n)

**The c1-dump caveat is closed — and flips to a net win.** Hashers now
lz4-encode page records off the writer thread (`hasher_loop` pre-encodes,
`write_record_pre_encoded` appends verbatim; mem codec = lz4, fs stays
zstd-3 via the algo byte). Dig re-run (`out/p20-compress-ab-f1`, same
compress-ab.sh shape):

- **c1 baseline dump 5.27–5.49 s vs 10.4 s off-arm — 2× FASTER than
  uncompressed** (parallel lz4 at ~2.6 GB/s/core + halved write bytes in
  the dump window beat the uncompressed append+writeback path). Verb
  walls 25.6 vs 41.7 s median (−16 s/run); whole-run ~46 vs ~71 s.
- Store delta 1,024–1,130 MB/checkpoint at lz4 (vs 643–737 zstd, vs
  ~2.7 GB off) — real-RAM ratio −61% (lz4) vs −74% (zstd): the recorded
  tradeoff for killing the dump regression.
- Pytest step: 17.46/18.31/23.30 on vs 16.14–16.69 off (median +11.5%).
  The on-arm carries a serve-side noise signature (on-2 8.2 s Σserve on
  create/mkdir — metadata classes that never touch a codec; the §4f
  single-cell rule) while the identical fs code path read +2.2% in the
  zstd run. Call: indeterminate this run — firmed by the write-heavy dig
  and one quiet-host rep (both recorded below/§4n as they land).
- Tests 361 → 363 (lz4 cross-codec unit; hash-pool compression cell).
  gate9d r4 re-pinned accordingly.

## Outcome — 20-F3 write-heavy dig (landed 2026-08-15; §4n)

`compress-wr-ab.sh` on the new `fsdig8wr__pytest-5631` instance (the FC
trajectory is baked into the fixture image — the harness `--frozen` flag
feeds only the completeness reference; the fixture gotcha is recorded in
§5): the fsdig8 trajectory + 3 steps (cp -a /usr/lib → /testbed/wrload,
538 MB into the overlay; drop_caches + sha256 walk back; rm + drop).
3+3, §4k config both arms (`out/p20-compress-wr-ab`).

- **Content oracle: PASS** — one WR_READBACK hash across all 6 cells;
  the compressed arm serves bit-identical content through
  write → checkpoint → cold-read. rc clean 6/6, completeness 9/9.
- **Pytest step firmed: 17.86 vs 17.53 s median (+1.9%)** — with the
  zstd run's +2.2% and against the F1 run's outlier-driven +11.5%, the
  reading is "no regression beyond §4f"; the kill bar holds.
- **WR copy (write path): 18.36 vs 16.94 s median (+8.4%)** — zstd on
  538 MB of fs writes, the expected small real cost.
- **WR readback (cold compressed reads): 19.66 vs 17.12 s median
  (+14.8%, +2.5 s)** — the FIRST measured cost on the decode path.
  Attribution (the S1 pre-registered suspect, now measured): every
  128 KiB FUSE read of a chunked file re-reads the whole ~0.3 MB
  compressed record from the pack and decompresses its covering unit
  (op counts identical across arms, 126k; guest rd 2.05 GB both arms).
  **The decoded-chunk cache decision FIRES** (capacity-bounded,
  keyed by content hash — immutable records need no invalidation).
- Verb walls 25.7–29.0 vs 41.3–42.4 s — the F1 dump win holds under
  the write load.

## 20-F4 (from the F3 measurement): decoded-chunk cache

PackStore gains a capacity-bounded decoded-chunk cache on the cchunk
read path (content-hash keyed, no invalidation — records are
immutable). Bar: WR-readback median back within the §4f band of the
off-arm; no regression elsewhere. (Outcome lands with its re-run.)

### F4 outcome (landed 2026-08-15; `out/p20-compress-wr-ab-f4`)

**PARTIAL PASS — most of the F3 cost recovered, a small real residual
recorded.** The cache (32-entry FIFO, content-hash keyed) cut the WR
readback regression from +14.8% to **+8.0%** (18.45 vs 17.08 s median;
+1.4 s per 538 MB cold compressed read; tight non-overlapping spreads
say the residual is real, not noise). Oracle PASS again (one WR_READBACK
hash × 6 cells), rc clean. Elsewhere no regressions: c1 dump 5.16 vs
10.05 s, verb walls 25.9 vs 41.0 s, store delta −58%/checkpoint with the
538 MB payload in-store (1.66/1.71 GB vs 4.03/4.10 GB). Residual
attribution: per-FUSE-op cache-hit path (lock + hash + 128 KiB memcpy)
plus first-touch full-chunk decode; further levers recorded, unfunded —
cache sharding, guest readahead window (cuts op count at the source).
Pytest step across the three clean interleaved runs: +2.2% / +1.9% /
+5.1% — the Phase-20 verdict stands: **no regression that survives the
§4f discipline, against −61%/−74% store bytes and −15 s/run verb walls**.

## Outcome — 20-F2 artifact-v2 (landed 2026-08-15; §4n)

The S2 re-scope's artifact-v2 is built: when (and only when) the source
store is compressed, `export_artifact` emits `"avsnp2\0\0" ‖ verbatim
stored mman/mtail/chunk records ‖ le32 count ‖ count × le32 lens` —
compressed records travel verbatim, so the wire inherits the store's
−61%/−74% mem ratio. Fetch auto-detects the magic; v1 stays
byte-identical on plain stores (the existing gates' byte/GET-count
oracles hold). The fixed-stride `CHUNK_RECORD_LEN` arithmetic is gone
from all six sites: a `ChunkArea` (base + lengths, cached prefix sums)
drives fetch_snapshot's run coalescing and FetchingChunks' index (now
hash→position) — offsets stay cumulative-sum arithmetic in both
layouts. adopt() is unchanged: a c-record decodes, verifies the
plaintext hash, and the TARGET store's own encode point re-stores it
(so a v2 artifact fetched into a plain store lands as plaintext —
tested). One deliberate behavior change: the pre-warm fast path now
spends one tiny probe GET to learn the artifact version (recorded in
the code comments). Tests: artifact_v2_round_trip_on_a_v3_store (layout
assertions, compressed fetch stats, FetchingChunks miss + prefetch
content-checked per page) and artifact_v2_fetches_into_a_plain_store_
as_plaintext; 365 → 366 with F4's cache test. **20-S2 fabric re-run
LANDED 2026-08-16 — SHIP, both bars** (same-HEAD plain/zstd pairs;
gate9.5 12/12 both arms: wire −25.6% cold / −39.8% warm against a
−25.6% store-mem reduction, bar 20.5%; gate9e: fault-driven cold fetch
−50.1% against mem.pack −31.2%, bar 24.9% — the fault-touched working
set compresses better than the whole image; full numbers in explore.md
20-S2 + baselines-config.md §4n). Gate-script fix riding along: gate9e
f3's torn-artifact walk is now artifact-layout-aware (the v1
fixed-stride walk mis-tore v2 artifacts — the serve still died loud,
nothing fabricated; the arm's mechanics just expected the death at
first fetch-on-miss). Bar-watch: gate9e warm_serve_adoption's 2%
trickle bar measured marginal (0.89/2.00/2.02/2.19% across four runs,
both arms — no compression correlation); flagged for owner re-budget,
untouched here.
