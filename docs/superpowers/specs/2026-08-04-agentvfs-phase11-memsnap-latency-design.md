# AgentVFS Phase 11: memsnap Latency — Streaming Capture, Parallel Hashing, Mapped-Ram, Prefetch Restore

- Status: **landed** (2026-08-04; Gate 11 16/16 × 3 consecutive counted
  runs + 1 independent verification + 1 confirming run after a harness
  repair; budgets frozen in the gate header from warmup evidence before
  the counted runs — no miscalibrations)
- Parent: `docs/explore.md` ("Phase 11 — Optional: memsnap latency")
- Prereqs: Phase 9a (CAS memory snapshots), 9b (uffd-served restore), 9.5/9.7
  (cross-host fetch/serve), 9d (FC memory CAS + runtime COW)
- Hard constraint (declared pre-implementation): the **frozen-capture model
  stays**. Capture remains stop-the-world at the checkpoint boundary; pre-copy
  / live-migration capture is rejected as a direction because P4's structural
  pairing (mman `branch` + `fs_root`) is defined at that one instant.

## Context

Snapshot+restore latency is the parameter that decides whether fork-based
speculation wins (Phase 10: the ~855 ms snapshot sits in every speculation
window and cannot overlap the actor's think). The measured budget, Gates
6/9a/9b/9c/9d/9.5/9.7: capture (guest stopped) 381–485 ms FC / 927–1270 ms
QEMU at 512 MiB; split 487–886 ms and join 351–362 ms serialized after
capture; export 426 ms; eager restore 274–333 ms per child; lazy restore
113–176 ms; cross-host cold resume 4.6–7.2 s vs ~310 ms warm. This phase
removes the serialized convert steps from the capture critical path,
parallelizes the per-page CPU work, adopts QEMU's fixed-offset stream format
where available, and attacks the post-resume fault trickle with recorded
working-set hints and extent-batched fault fills.

## Verified facts (from recon, 2026-08-04)

Code paths (agentvfs crate):

- `split_stream<R: Read>` (`src/agentvfs/src/memsnap.rs:354`) is a pure
  sequential cursor parser — `rd_exact`/`rd_be64` readers
  (`memsnap.rs:120-146`), no seeks, no mmap, no up-front length; RAM geometry
  arrives in-band via MEM_SIZE (`memsnap.rs:528-542`); the device tail is one
  `read_to_end` drain (`memsnap.rs:435,461`). The CLI wraps the path in
  `File::open` + `BufReader` (`src/agentvfs/src/bin/memsnap.rs:462-469`), so
  a FIFO path works today; a growing *regular file* false-positives
  "truncated stream" at the current EOF (`memsnap.rs:122-124`) — blocking
  sources only.
- Chunk hashing is fused into `MemStore::write_record`
  (`src/agentvfs/src/pack_store.rs:1427-1443`): hash → dedup check → encode →
  append at the `mem_len` cursor → buffer IndexMem envelope, all under
  `&mut self`. Call sites: `memsnap.rs:583` (QEMU), `memsnap_fc.rs:85` (FC).
  Zero pages are never hashed (zero collapse, `memsnap.rs:77-81`). Slot
  assignment `slot = off / PAGE_SIZE` (`memsnap.rs:578`) depends only on the
  record header; duplicate slots are last-writer-wins in parse order
  (`memsnap.rs:584`). mem.pack append order has no semantic weight — all
  reads are by-hash positional (`pack_store.rs:1448-1459`), recovery rebuilds
  from IndexMem envelopes, and the export artifact's chunk order is manifest
  slot order (`memsnap.rs:814-826`), not pack order.
- `commit()` is batched (`pack_store.rs:1468-1490`): fsync mem.pack →
  IndexMem envelopes → fsync meta.log; split commits once at end
  (`memsnap.rs:500`).
- Serve fills one page per fault: `UFFDIO_COPY { len: PAGE_SIZE }` /
  `UFFDIO_ZEROPAGE { range_len: PAGE_SIZE }` (`src/agentvfs/src/memserve.rs:696-717`,
  `src/agentvfs/src/memserve_fc.rs:354-400`); EEXIST → skip
  (`memserve.rs:702,717`). Cross-host miss coalescing is in *artifact order*,
  window 32 (`memserve.rs:517-559`); there is no fault-address readahead.
  Serve already runs its loop on a `std::thread` with chunks behind
  `SharedChunks = Arc<Mutex<Box<dyn ChunkSource + Send>>>`
  (`memserve.rs:397-401,982-993`); the mutex is held across a network batch
  (`memserve.rs:706`). No per-page faulted bitmap exists — aggregate
  `ServeStats` only (`memserve.rs:625-630`).
- The manifest codec hard-rejects trailing bytes (`memsnap.rs:319-321`) —
  no in-place extension; v2/v3 were version bumps. Record tags
  (`b"chunk"`, `b"mtail"`, `b"mman"`, `memsnap.rs:31-33`) need no store-layer
  dispatch: `read_record` verifies tag-by-hash (`pack_store.rs:1448-1458`).
- No parallelism crate anywhere in the workspace (grep-clean for
  rayon/crossbeam/threadpool in all Cargo.tomls; blake3 1.8.5 without its
  rayon feature). Parallel work must ride `std::thread` + `std::sync::mpsc`.

mapped-ram (vendored QEMU 11.0.91, `thirdparty/qemu`):

- Capability `mapped-ram`, documented "since 9.0"
  (`thirdparty/qemu/qapi/migration.json:524-526,544`;
  `migration/options.c:217,346-350`); enabled both sides via QMP
  `migrate-set-capabilities`. **The host gate QEMU is 8.2.2 and the
  capability is absent** (verified over QMP `query-migrate-capabilities`,
  2026-08-04) — the live arm is conditional on the host, format conformance
  is proven synthetically.
- Requires a seekable channel — `file:` URI only
  (`migration/migration.c:192-230`); `exec:`/`fd:`/`tcp:` are rejected. So
  mapped-ram does **not** compose with exec-streamed split (Design items 1
  and 3 are alternative capture paths). Multifd composes (packet framing
  disabled, channels pwrite at file offsets, `migration/multifd.c:139-142,716-720`);
  `direct-io` (9.1+) honored with mapped-ram+multifd (`options.c:844-861`).
  Incompatible with postcopy, xbzrle, TLS, multifd compression.
- Format (writer `migration/ram.c:3112-3151`, reader `ram.c:4148-4226`,
  reference parser `scripts/analyze-migration.py:151-235`): savevm framing
  unchanged (QEVM header + config section listing the capability,
  `migration/savevm.c:1324-1367,440-452`). RAM section body: be64
  `ram_bytes_total|MEM_SIZE` (flag 0x004), then per ramblock: u8 idstr_len ‖
  idstr ‖ be64 used_length ‖ **MappedRamHeader** (28 bytes,
  `ram.c:2998-3017`): be32 version=1, be64 page_size, be64 bitmap_offset,
  be64 pages_offset. Layout (`ram.c:3019-3059`): bitmap_offset = just past
  this block's header; bitmap_size = ceil(num_pages/64)*8; pages_offset =
  ROUND_UP(bitmap_end, 1 MiB) (`MAPPED_RAM_FILE_OFFSET_ALIGNMENT`,
  `ram.c:86`); the sequential cursor reserves pages_offset+used_length.
  Page i, if bit i set, is verbatim at `pages_offset + i*page_size`
  (`ram.c:1271-1274`); zero pages are absent (bit clear, `ram.c:1230-1234`).
  The bitmap is pwritten at save-complete before EOS (`ram.c:3212-3236`) in
  **host byte order, LSB-first** (unlike the BE stream). EOS at the
  sequential cursor, then device sections sequentially as today. Loader
  sanity: header version ≤ 1, page_size match, pages_offset page-aligned
  (`ram.c:3061-3094,4173`); the 1 MiB alignment is not enforced on load.
  The destination must enable the capability before the RAM section parses
  (`ram.c:4219`), enforced by config-record capability validation
  (`savevm.c:346-405`) — restore flows use `-incoming defer` + QMP.
- Gate scripts today use plain `file:` URIs and never call
  migrate-set-capabilities (`scripts/gate9-memsnap.sh:279,500`;
  `scripts/gate9b-runcow.sh:557`); QEMU 8.2.2 supports `exec:` URIs
  (`migration/channel.c:361-370`, `migration/exec.c:43-59`).

## Design

1. **Stream the split (legacy stream).** `memsnap split - <store>` reads the
   stream from stdin (BufReader over a blocking source); FIFO paths already
   work. Capture flows may then pipe QEMU straight into split:
   `migrate {'uri':'exec:memsnap split - <store> > <mhash.out>'}` (the exec
   channel wraps `/bin/sh -c`; stdout is redirected so QEMU's unread pipe
   can never back-pressure). Split overlaps capture; what remains
   post-`completed` is the tail drain + mman + one commit. Durability shape
   unchanged: single commit at end (P3); a crash mid-split leaves
   unindexed bytes recovery ignores, exactly as today. No parser change —
   the parser is already sequential; the work is the CLI stdin form, a
   read-wrapper that never treats a blocking read's short read as EOF, and
   the gate plumbing.
2. **Parallelize hashing.** Three-stage pipeline over
   `std::thread::scope`: parse thread (unchanged cursor logic) → bounded
   `sync_channel` (capacity 4×workers) of `(seq, block_idx, slot, body)` →
   N hasher threads (blake3 of `tag ‖ body`, the only pure work) → bounded
   completion channel → writer thread owning `&mut MemStore`:
   `write_record` on arrival (append order unconstrained, Fact 2), and
   `(seq, slot, hash)` through a BTreeMap whose contiguous in-order prefix
   fills `page_hashes[slot]` — preserving last-writer-wins in *parse* order
   for duplicate slots. At EOS the parse thread closes channels, joins the
   writer, and assembles block manifests. N = `--hash-threads`
   (default `available_parallelism`, cap 8); `--hash-threads 1` preserves
   today's exact single-threaded path for A/B. The body build
   (`le64 ‖ page` copy) moves into the parse thread's send side (it already
   touches the page). Zero pages bypass the pool entirely. FC split reuses
   the same pool helper if it drops in cleanly (rider, not a gate arm).
3. **mapped-ram split and join.** Detection: parse the configuration
   section's capability list (u8-len ASCII names, `savevm.c:440-452`) out of
   the already-captured prefix; `mapped-ram` present → mapped parse.
   Split: after MEM_SIZE, per block read idstr + used_length +
   MappedRamHeader (reject version > 1, page_size ≠ 4096, or the
   x-ignore-shared/postcopy conditional fields — loud); pread the bitmap at
   bitmap_offset (host byte order, LSB-first); for each set bit pread the
   page at `pages_offset + slot*4096` and feed the Design-2 pool. Random
   access by construction: requires a seekable `File` (not stdin; mutually
   exclusive with Design 1). Join: emit the same section shape as legacy
   join but with mapped-ram block entries; layout self-describes, so join
   computes QEMU's arithmetic (bitmap after header, pages 1 MiB-aligned,
   cursor reserves the region), pwrites bitmap (LSB-first) and nonzero
   chunk payloads, ftruncates to the reserved end (sparse OK — the loader
   reads only the bitmap and set-bit pages). `join --light` writes a bitmap
   whose bits cover only the included slots (sub-1 MiB legacy region +
   small blocks) — the 9b lazy flow unchanged otherwise. Output format
   defaults to the input's (from the prefix's capability list);
   `--format=legacy|mapped-ram` overrides. Conformance is synthetic on this
   host: golden streams built per the vendored reader/writer, round-trip
   through split/join, byte-compared against the legacy join of the same
   manifest for content equality; the live arm activates when the host QEMU
   gains the capability.
4. **Touched-set prefetch (`thint`).** New record tag `b"thint"`; body =
   manifest_hash(32) ‖ block_count u32 LE ‖ per block: name_len u8 ‖ name ‖
   bitmap_len u32 LE ‖ bitmap (bit i = slot i was served via UFFDIO_COPY —
   zero slots need no prefetch). Serve records the bitmap alongside
   `page_hashes` (record at fault resolution, before the copy, so EEXIST
   skips still count); at exit it writes the record + commits and prints
   `TOUCHED <hex>` beside the existing `SERVED`/`FETCHED` lines. Discovery
   is explicit: the orchestrator threads the hash (the manifest is not
   trailing-extensible, and post-restore data cannot be named by a
   split-time manifest — Facts). `serve --hints <hex>` loads the record,
   hard-errors if its embedded manifest hash ≠ the served manifest (loud,
   per P5's spirit), and spawns a prefetch thread (Arc::clone of
   SharedChunks + cloned BlockManifests — the 9b serve thread already shows
   the pattern) that resolves hinted slots in ascending slot order through
   the ChunkSource. Under `--fetch` this warms the store in bulk (the cold
   cross-host resume arm); without `--fetch` it is a near-no-op unless
   `--prefault` is also given, which additionally UFFDIO_COPYs hinted slots
   into guest RAM after registration/ready (default off: the light-child
   memory model is a feature; the gate reports the RSS delta openly).
   Recorded caveat: prefetch and fault serving serialize on the
   SharedChunks mutex across a network batch — correct, potentially
   head-of-line; measured, not hidden. FC serve gets the same flags.
5. **Fault readahead.** On a COPY fault at slot s: extend over contiguous
   non-zero slots (same block, inside the VMA, cap `--readahead` pages,
   default 32, 0 = today's per-page behavior), resolve each hash through
   the ChunkSource (the first miss's coalesced fetch already covers much of
   the run — artifact order ≈ slot order), concatenate, one UFFDIO_COPY for
   the extent. Kernel semantics: return > 0 = bytes copied (partial — the
   rest already populated, no future faults for them), EEXIST = whole
   extent present → skip; both handled as today per page. Contiguous zero
   slots likewise coalesce into one UFFDIO_ZEROPAGE. Stats gain
   `extents_served`; the SERVED line reports both. FC `fill_fault` gets the
   same run logic.
6. **Non-goals.** Relaxing the frozen-capture model (pre-copy/live
   migration) — rejected, see header. Guest page-cache elision from the RAM
   image; warm-pool pre-spawned children; scheduler-engaging Dragonfly
   fetch modes (9.7's recorded future work); multifd/direct-io capture
   tuning beyond what the mapped-ram arm needs; any new crate dependency.

## Gate 11 (sketch — budgets frozen in the gate header from warmup evidence before counted runs)

Script `scripts/gate11-memsnap-latency.sh`, self-contained per convention
(`GATE11_PASS`/`GATE11_FAIL` stamps, summary line, idempotent teardown).

- **A0 baseline anchors**: legacy capture+split (9a flow) on the 512 MiB
  fixture; record migrate-completed→split-done delta and single-threaded
  split wall time.
- **S1 streaming**: `exec:`-piped split during capture; assert split-done
  minus migrate-completed ≤ budget (vs A0's full split duration), store
  passes the 9a check set (join restores, marker sha256, children verify).
- **S2 parallel**: same captured stream, `--hash-threads 1` vs N; assert
  byte-identical manifest hash (same input → same manifest) and speedup ≥
  budget.
- **S3 mapped-ram**: probe `query-migrate-capabilities`; absent → stamp
  `GATE11_SKIP mapped_ram_live (host QEMU 8.2.2, capability since 9.0)` and
  rely on the synthetic cargo conformance (which runs regardless); present
  → full live arm (capture with mapped-ram, split, join full + light,
  children restore + verify + 9b check set).
- **R1 readahead**: 9b lazy flow, `--readahead 0` vs 32; assert identical
  guest-visible results, cont→verify latency ≤, and faults/ioctl count
  reduction from the SERVED stats.
- **R2 prefetch**: 9.7-shaped cold cross-host arm: first serve emits
  TOUCHED; second serve with `--hints` on a fresh store; assert
  cont→LIGHT_OK improvement ≥ budget vs no-hints, bytes-adopted equality,
  and hint-manifest mismatch → loud nonzero exit. `--prefault` arm reports
  resume latency vs RSS delta openly (no budget, evidence only).
- Run protocol: 3 consecutive counted runs + 1 independent verification;
  miscalibrations stamped, not retconned. Regression: Gate 9a, Gate 9b,
  `cargo test -p agentvfs` (225 + new), clippy clean.

## Risks / open questions

- mapped-ram live arm cannot run on this host (QEMU 8.2.2) — synthetic
  conformance only; risk that a real QEMU ≥ 9.0 writer deviates (multifd
  interplay, direct-io padding) is bounded by the vendored 11.0.91 reader
  being the conformance oracle, and the arm self-activates on a newer host.
- `exec:` channel quirks (sh wrapping, stdout back-pressure) — mitigated by
  stdout redirection; FIFO fallback documented.
- Parallel-pool ordering bugs (duplicate slots) — dedicated tests with
  crafted duplicate-slot streams; `--hash-threads 1` keeps a known-good A/B.
- Readahead partial-copy/EEXIST extent semantics — unit tests with
  pre-populated pages; mis-sized extents would fault again, correctness is
  kernel-guaranteed (a missed page still faults).
- Prefetch head-of-line on the SharedChunks mutex — measured openly in R2;
  if it dominates, a split mutex (index vs fetch) is the follow-up, not this
  phase. **(Landed 2026-08-05 — see the Phase-12 spec's Follow-up notes.)**

## Implementation notes

- Layout: mapped-ram codec in a new `src/agentvfs/src/memsnap_mapped.rs`
  (split/join helpers, golden-stream builders shared with tests);
  `memsnap.rs` keeps the legacy path and gains format detection + dispatch;
  the hash pool is a small generic helper in `memsnap.rs` reused by FC
  split (rider). Serve changes in `memserve.rs` + `memserve_fc.rs`; `thint`
  codec next to the manifest codec in `memsnap.rs`; CLI wiring in
  `bin/memsnap.rs` (`split -`, `--hash-threads`, `--format`, serve
  `--hints`/`--prefault`/`--readahead`).
- Tests land in the existing integration files (`src/agentvfs/tests/
  memsnap.rs`, `memserve.rs`, `memsnap_fc.rs`, `memserve_fc.rs`) plus
  `tests/memsnap_mapped.rs` for the synthetic conformance.
- Build/check loop: `cargo test -p agentvfs`, `cargo clippy -p agentvfs --
  -D warnings`; no new dependencies.

## Landed implementation notes (2026-08-04, Gate 11)

Gate 11 passed 16/16 on 3 consecutive counted runs + independent
verification + 1 confirming run (run4, after a harness repair); budgets
frozen in the gate header from warmup evidence — no miscalibrations.
`cargo test -p agentvfs` 257/257; clippy clean; gate9-memsnap and
gate9b-runcow re-run unmodified, green. Recorded deviations and
gate-found findings, all deliberate:

1. **UFFDIO extent partial-fill semantics (Design 5 corrected).** The
   spec's "return > 0 = bytes copied" does not occur on the 6.17 host:
   partial COPY/ZEROPAGE extents return **−1 EAGAIN** with the out-field
   holding bytes filled (`fs/userfaultfd.c`: `ret = range.len ==
   requested ? 0 : -EAGAIN`), verified in the kernel source and by
   strace. `fill_extent_ioctl` implements the full protocol: 0 = whole
   range; EEXIST = first page present → skip the extent; EAGAIN +
   positive out-field = partial (count those pages; the tail is already
   populated, anything still missing re-faults); EAGAIN + non-positive =
   mmap_changing race → 3× 1 ms retries, then loud-fatal. Treating
   EAGAIN as fatal was caught by the partial-copy test: the serve thread
   died, closing the uffd, and subsequent faults silently zero-filled —
   the never-fabricate hazard in miniature.
2. **mapped-ram block-list termination (recon corrected).** The RAM
   section's block list ends by counting `total_ram_bytes` down to zero
   (vendored 11.0.91 `parse_ramblocks`, ram.c:4266-4291) — there is no
   zero-idstr terminator entry; a zero-length idstr is rejected as
   corruption.
3. **mapped-ram bitmap size (recon corrected).** `ceil(num_pages/64)*8`
   (BITS_TO_LONGS × unsigned long, ram.c:3032,4184-4185), not
   `ceil(num_pages/8)` as `analyze-migration.py` reads; the C
   reader/writer is the conformance oracle. Split adds hardening beyond
   the loader: bitmap/pages overlap and reserved-region-past-EOF die
   loud; the 1 MiB pages_offset alignment is deliberately not enforced
   (the loader doesn't).
4. **thint transport gap (gate-found, Design 4 extended).** As specced,
   `--hints <hex>` reads only the local store — but a fresh-store
   cross-host serve has no way to obtain the record (the export artifact
   is manifest-keyed: mman ‖ mtail ‖ chunks). Added
   `memsnap export-thint <hex> <store> <out>` (wire form) and
   `serve --hints-file <path>` (verify/adopt, then the same manifest
   pinning; mutually exclusive with `--hints`; QEMU and FC serve).
   Tests: `thint_record_export_adopt_round_trip`,
   `adopt_thint_record_is_strict`.
5. **SERVED exit-line zeros (gate-found, latent since 9b).** The uffd
   read never observes child exit, so the serve-loop thread never
   returned and the exit snapshot read a zeroed stats Arc — 9b/9.7
   grepped progress lines, so it went unnoticed until Phase 11's exit
   line made stats contractual. Fixed by publishing exact live stats per
   fault (`ServeLoopOpts::live_stats`); a stop-flag/poll design was
   rejected on evidence — uffd `poll` returns POLLERR promptly (never
   waits), and a nonblocking-read sleep tick taxed trickle faults
   (cont→verify 111 ms → 9,695 ms). Test:
   `serve_loop_live_stats_are_exact_per_fault`.
6. **Parallel hashing (Design 2 refined).** The writer thread must not
   re-hash: `write_record` computes `object_hash` internally, which would
   have put 100% of the blake3 cost back on the single writer. Added
   `MemStore::write_record_hashed(tag, body, hash)` (byte-identical
   on-disk effect; a `debug_assert_eq!` re-verifies hash/body agreement
   in tests). The pool's seq invariant — every slot assignment consumes
   exactly one seq in parse order, zeros included — is what makes
   manifest hashes N-independent; mapped-ram and FC feeders route
   through `sink.zero`, never direct slot writes. Measured finding,
   stamped in the gate header: in the debug build split is
   parse/append-bound, so S2's speedup budget froze low (1.10×;
   measured 1.11–1.32×).
7. **Harness repairs (script bugs, not product; stamped in the gate
   header):** (a) warmup 1 captured at the wrong guest boundary, so
   restored children resumed past the verify prints — the streamed
   capture is capture-1-at-GO; (b) the verify step's archive ordering
   copied `raw.txt` before the summary stamp — fixed summary-first, runs
   1–3 re-archived from their full stdout captures (verified strict
   supersets), run4 proves the repaired path self-sufficient.
8. **Margin note (recorded openly).** The new default `--readahead 32`
   raises gate9b's light-child served bytes to 27.4 MB of its 32 MiB
   transfer-economy budget (pre-Phase-11 ~10 MB) — passing with a
   narrower margin; the mem.pack isolation check still holds because the
   thint record is written at serve exit, after 9b's measurement point.
9. **Prefault evidence (no budget, per the gate sketch).** Resume
   ≈ hints-only (2.9 s both), pc.ram RSS delta +0.9–1.4 MB — small
   because the light child's hinted working set is tiny; the flag's cost
   model is now measured rather than argued.
10. **S3 live arm.** Stamped `GATE11_SKIP mapped_ram_live` on every run
    (host QEMU 8.2.2; 23-capability probe archived per run); the arm is
    written and self-activates on a host with QEMU ≥ 9.0. Cosmetic,
    pre-existing, not fixed: `corrupt()`'s `memsnap: ` prefix doubles in
    CLI error text.
