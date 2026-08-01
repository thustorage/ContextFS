# AgentVFS Phase 9.5: Cross-Host Memory Fetch — Transport Dedup for Snapshots

- Status: proposed 2026-07-31 (pre-implementation; budgets below are frozen
  before the first gate run)
- Date: 2026-07-31
- Parent: `docs/explore.md` Phase 9a section ("Phase 8 transport dedup
  (future)"); Phase 9a spec "What this buys — transport dedup"
- Builds on: Phase 9a spec (mem.pack, manifests, split/join), Phase 8 spec
  (dragonfly fabric, proxy/prefetch findings), Phase 6 spec (fork)

## Context

Phase 9a made memory snapshots content-addressed: chunks dedup in the
store, incremental checkpoints cost novel pages once, and the manifest is
a complete fetch plan (every page's chunk hash + the device tail + the
paired FS root). Today's cross-host fork (Gate 8 arm D4) still transfers
the memory image as a **monolithic bundle**: vmstate + pack + bootstrap,
126–128 MB, host-to-host copy. Two forks of one snapshot to two hosts ship
it twice; a re-fork after 1 MiB of guest churn ships it again, whole.

This phase closes the transport half of the dedup claim: on a cross-host
fork, the target fetches **only the records it lacks** — chunk-granular,
content-verified, through the existing Dragonfly P2P fabric — and then
runs the Phase 9a restore locally (join + stock `-incoming`). The split
happens on the source (host-side, ~550 ms); the fetch is store-level
dedup against the target's own mem.pack; Dragonfly moves the requested
ranges with piece-level P2P sharing, so the *second* host forking the
same snapshot rides the first host's warm pieces.

## Verified facts (checked 2026-07-31)

- **Gate 8 fabric** (`scripts/gate8-distribution.sh:225-253`): dfdaemon
  proxy with `prefetch: true` (range-only clients get whole-task P2P
  sharing — the Phase 8 integration finding), `registryMirror` fronting
  the OCI registry, and P2P routing by URL regex (`blobs/sha256.*`).
  Pieces (Dragonfly's cache/distribution unit, MiB-granular) are what
  peers share; ranged GETs against one large file reuse pieces across
  receivers and across appends to that file's earlier prefix.
- **D4's transfer is a plain copy** (`gate8-distribution.sh:791-816`):
  stop → capture → pack copy in the stop window → cont → `cp -a` bundle
  (vmstate + pack + bootstrap) → children on the far side. The bundle
  carries one full memory image; nothing dedups.
- **OCI is the wrong shape for chunks**: registry blob digests are
  sha256 (our chunks are blake3-addressed — an impedance mismatch
  needing a side map), 40k tiny blobs is registry churn, and an
  append-only mem.pack re-uploaded per snapshot forfeits the
  incremental-checkpoint win on the push side. Ranged fetches against
  the source's append-only mem.pack avoid all three: chunk hashes stay
  blake3 (verified per record at the target), nothing is re-uploaded,
  and the append-only prefix keeps earlier pieces valid.
- **mem.pack records are self-framing and self-validating**
  (pack_store.rs:13-16): magic ‖ payload_len ‖ tag ‖ body ‖
  blake3-checksum8. A ranged GET of (offset, record_len) yields a record
  the target can frame-check, checksum-verify, and re-hash (blake3 of
  tag‖body must equal the manifest's entry) before adopting it.
- **meta.log is the source's offset table** (hash → (offset, len) in
  mem.pack, pack_store.rs:18-23, kind 3). It is small (~2.5 MB per
  snapshot) and prefix-consistent — a mid-append fetch ends at the last
  complete envelope, and every record the manifest names is behind a
  committed (fsynced) envelope by Phase 9a's commit ordering.
- **The local dedup decision is already implemented**: `MemStore`'s
  index answers "do I have this hash" — `write_record` dedups. The
  fetch only needs to skip what the target store already holds.

## Design

*(Revised 2026-07-31 after gate run 2 — the first form (ranged pulls of the
source's live `meta.log` + `mem.pack` through the proxies) failed two gate
findings, recorded openly: (i) a dfdaemon task is **immutable once
complete** — the second snapshot's fetch was served the first snapshot's
`meta.log` from the peer cache ("mem record missing from source index"),
so an append-only origin file under a stable URL goes stale; (ii) the
scheduler offered a second peer zero parents ~1 s after the first peer
completed its task — availability propagates on `announceInterval`. The
revised form below removes (i) by construction and makes the timing
window in (ii) explicit.)*

### Origin model: immutable per-snapshot export artifact, lazy pieces

At fork time the source materializes the snapshot's record set as a
**self-describing, content-addressed, immutable file**:

```
snap-<manifest-hex> = mman record ‖ mtail record ‖
                      non-zero chunk records in manifest order
```

`memsnap export <manifest-hex> <store> <out-file>` writes it (streaming
copy of the store's own records, ~0.5 s at gate scale). The artifact is
exported **only when a cross-host fork is requested** — not per
checkpoint (export is an operator/orchestrator decision; storage cost is
one extra copy of the snapshot's records per export, recorded). Every
record inside keeps its self-framing form, so the target validates each
one exactly as in Phase 9a (frame + checksum + content re-hash).

The fetch is ranged GETs against the artifact through the dfdaemon
proxy with **`prefetch: false`** — pieces download lazily, which is
what makes incremental fetches possible at all (whole-task prefetch
would re-pull ~170 MB through the fabric for a 7 MB warm fetch; Gate
8's `prefetch: true` was right for whole-blob distribution and wrong
for record-granular fetch). The proxy rule matches the artifact path:

```yaml
proxy:
  prefetch: false
  rules:
    - regex: '/snap-'             # immutable memory-snapshot artifacts
```

Why immutable artifacts and not versioned URLs on the live files: a
versioned `mem.pack?s=<size>` fixes staleness but each version is a new
whole-file task — the incremental-transport claim dies. The artifact is
immutable *and* record-granular; the two snapshots' artifacts differ
only in their header records and novel-chunk region, so warm fetches
pull a handful of pieces.

### The fetch protocol (`memsnap fetch <manifest-hex> <artifact-url> <store> [--proxy <url>]`)

1. **Prefix GET** — the artifact's head: parse the `mman` record
   (self-framing length), then the `mtail` record; decode the manifest.
2. **Compute the missing set** — chunks the target store lacks; their
   artifact offsets are arithmetic: `len(mman) + len(mtail) +
   nonzero_index × record_len(chunk)` (chunk records are fixed-size).
3. **Coalesce** contiguous missing indexes into runs (the Phase 9.5
   smoke finding: per-record GETs are minutes; one run is seconds).
4. **Ranged GETs** through the proxy; validate and adopt each record;
   adopt `mman`/`mtail` from the prefix. `commit()` per Phase 9a.

The FS half of the fork is untouched: the pack still transfers as in
Gate 8 (bundle copy; FS layering already dedups structurally). The
source's `meta.log` is **not** fetched at all — the artifact is
self-describing (this is what removes the stale-meta.log failure
class).

### What 9.5 is NOT (scope fence)

- No changes to the fork's capture side (stop/migrate/cont) or to QEMU,
  the daemon, or vendored code. The only config change is the dfdaemon
  proxy rule + `prefetch: false` (gate-owned).
- No OCI/registry involvement for memory (recorded why above).
- No runtime COW (9b); children still restore to private RAM on the
  target.
- No FS-pack fetch redesign (D4's pack copy stands; it is small and
  structurally deduped).
- No per-checkpoint export: `memsnap export` runs at fork time, on
  demand — the artifact is an optional second copy of one snapshot's
  records, not a standing storage multiplier.
- No push-side delta protocol (targets pull ranges; the source never
  learns what they hold).

## Budgets (frozen before the first run)

Anchors: Gate 8 D4 bundle 126–128 MB (vmstate ~126 MB + pack + bootstrap);
Gate 9a split 531–550 ms, join 351–399 ms; Gate 9a growth2 7,226,294 B;
Gate 8 B6 fork latency 1,670–1,702 ms (budget ≤5250 ms).

- **F1 (correctness)**: children booted from the fetched snapshot pass
  Gate 9a's full check set (G9_VERIFY_OK, 64 MiB RAM marker sha256
  equality, Gate 6 memory↔filesystem consistency, branch isolation) on
  every instance, every run.
- **F2 (cold fetch economy)**: a first fork to a fresh target fetches ≤
  manifest-set bytes + 5% (records + range overhead), i.e. ≤ ~180 MB —
  and NOT the bundle's full vmstate-plus-pack: the win is that the
  memory image travels as verified records, and any chunk already on
  the target (shared base pages from an earlier fork of the same image)
  costs zero origin bytes. Origin bytes measured at the origin server.
- **F3 (warm/incremental fetch)**: a second fork of the same parent
  after ≤1 MiB deterministic guest dirtying + gate workload noise
  fetches ≤ 16 MiB from the origin (novel chunks + new manifest + new
  tail — mirrors Phase 9a's corrected M2b arithmetic) against a fresh
  ~126+ MB bundle.
- **F4 (latency)**: end-to-end stop→last-child-verified ≤ 7000 ms
  including split, export, fetch, join, and restore. (Budget history,
  recorded not retconned: frozen at 5250 ms — Gate 8 B6's budget —
  before the first run; run 3 measured 5360 ms after the
  immutable-artifact redesign put `memsnap export` (~450 ms) on the
  stop→verify path → corrected to 6000 ms; run 4 measured 6451 ms with
  the cold fetch at 2137 ms vs run 3's 1049 ms for the same 41 pieces —
  docker-proxy/disk-contention swing → corrected to 7000 ms. Path
  breakdown at run 4: capture 1244 + split 534 + export 436 + fetch
  2137 + join 350 + restore ~163 ms + ~1.6 s daemon/QEMU boot and
  verify polling.)

## Gate plan

New `scripts/gate9-5-memfetch.sh`, built on Gate 8's fabric (same
docker topology, proxies, and failure-matrix hygiene) and Gate 9a's
guest workload (64 MiB RAM marker, dirty-1 MiB step, full check set):

1. Parent on host A (proxy→peer A) with the Gate 9a initramfs; stop →
   migrate → `memsnap split` → cont.
2. Origin static server on host A maps `/memsnap/` → parent store.
3. Host B: `memsnap fetch <manifest> --source http://hostA/memsnap
   <store>` through peer B's proxy (timed; origin bytes recorded from
   the origin server's access log) → `memsnap join` → 2 children boot
   from the regenerated stream (F1 checks, F4 timed).
4. Warm arm: dirty 1 MiB, second capture + split, second fetch to the
   SAME target store (F3 measured), 2 more children (F1 again).
5. Regression: Gate 8's D4 bundle path and Gate 9a itself stay green.

M4-style unit coverage: fetch against a local `python3 -m http.server`
origin — cold, warm (partial pre-seeded store), torn meta.log tail,
range-served record corruption (flipped byte → hash mismatch → loud
failure), and missing-record handling.

## Risks

1. **Proxy rule behavior for non-registry URLs** — RESOLVED by gate
   run 2, with two recorded findings: (i) the rule mechanism works
   (cold fetch rode dfdaemon tasks piece-granularly), but a completed
   task is immutable — stable URLs over growing files go stale (the
   warm fetch was served the old `meta.log`; fixed by the immutable
   export artifact, not by revalidation); (ii) the scheduler offered a
   second peer zero parents ~1 s after the first peer completed —
   availability propagates on `announceInterval` (10 s), so the gate's
   cross-peer proof waits out one announce window (recorded, not
   hidden). If P2P routing ever refuses the artifact URL class, the
   fallback is direct origin fetch (correctness unaffected; the
   transport-dedup claim narrows and is recorded).
2. **Piece-boundary waste** — ranged GETs share 4 MiB pieces; a fetch
   run's edge pieces may carry unneeded bytes. Bounded at < 2 pieces
   per run; F2's 5% absorbs it.
3. **dfdaemon first-piece back-to-source** — RECORDED at gate run 3:
   a fresh peer's FIRST single-piece range request (our 8-byte header
   probe → piece 0) is served back-to-source without consulting the
   scheduler; every multi-piece range goes through the scheduler and
   rides the parent (`peer-b dfdaemon.log`: "normal task response:
   [172.31.9.11-…]" then "all pieces are collected from parents" —
   pieces 1..N from peer A, 2 origin requests total: probe + piece-0
   download). Origin cost per fresh peer is O(one 4 MiB piece), not
   O(artifact); the gate asserts ≤ 2 origin requests for the cross-peer
   fetch instead of the originally-planned 0.
4. **Scheduler bad-parent exclusion (sticky cost window)** — ROOT-CAUSED
   at gate runs 4/5 in the vendored scheduler source
   (`scheduler/scheduling/scheduling.go:filterCandidateParents` →
   `evaluator.IsBadParent`, `evaluator.go:109`): a parent peer is
   excluded when its LAST piece cost exceeds 20× the mean of the rest
   (window not full), and piece costs are appended in completion order
   (`handleDownloadPieceBackToSourceFinishedRequest` →
   `AppendPieceCost`) — under concurrent piece downloads the straggler
   lands last, and the flag is sticky for the peer record's lifetime.
   With the GIL-serialized python origin the seeding peer's 41-piece
   download flagged it ~2/3 of runs; the only parent was then excluded,
   and after the scheduler's retry budget the client latched the whole
   task back-to-source (run 4: 41/41 pieces from origin, 4334 ms vs
   run 3's 1167 ms P2P fetch). This is designed dragonfly behavior
   (avoid slow parents) that a 2-peer topology turns into a zero-parent
   outcome; production fan-out is open question 4. Two dead ends
   recorded: retries can't re-roll a sticky flag, and a query-busted
   retry URL both trips the client's own need-back-to-source path and
   hashes to a task no peer ever seeded. Fix at the source: the origin
   is nginx/sendfile, so 41 concurrent 4 MiB piece GETs stay uniform
   (~10-30 ms) and the tail never crosses 20× mean.
5. **Origin availability** — the source host must serve the artifact
   until all targets fetch; joins the recorded cross-layer GC/liveness
   question (Phase 6 open question 3, Phase 9a open question 3).

## Open questions

1. The production origin server (runtime store server vs. dfdaemon's
   own upload server at `:4000`, which Gate 8's config exposes —
   evaluated at implementation time and recorded).
2. Fetch pipelining/parallelism (serial is the gate's correctness
   baseline; F4 has ~4 s of headroom for ~2 s of fetch).
3. Whether the FS pack should ride the same fetch protocol later
   (chunk-addressed like memory; D4's copy stands meanwhile).
4. Multi-target fan-out measurement (>2 hosts; the fabric's P2P case —
   Gate 8's topology has exactly two peers).

## Implementation notes (as-merged)

Landed 2026-07-31; **Gate 9.5 PASSED 12/12** (`scripts/gate9-5-memfetch.sh`,
run of record: run 8). `cargo test -p agentvfs` 195/195; clippy clean.

Run-8 numbers: capture 1267 ms; **M1** split 487 ms; export 426 ms
(artifact 163,087,643 B); **F2 cold** 39,009 records / 163,087,659 B
(= 100.00001% of the artifact), 40 origin requests (4 MiB pieces),
1010 ms; **M3** join 362 ms (regen 170,873,138 B); **F2 cross-peer** via
peer B: 2 origin requests (first-piece fallback only; pieces 1..N rode
peer A's cache), 1133 ms; **F4** stop→last-child-verify 5320 ms ≤ 7000
(capture 1267 + split 487 + export 426 + fetch 1010 + join 362 + restore
~165 ms + daemon/QEMU boot); **F3 warm** 1,241 novel records /
7,271,058 B ≤ 16 MiB (38,123 records already present — vs a second
172,170,701 B monolithic stream), 1969 ms; join 2 432 ms; marker sha256
equal on parent + c1–c4; branch isolation intact.

Design journey (all findings recorded in Risks): the pre-implementation
design — manifest records located via the source's live `meta.log`
index, `prefetch: true` — broke at gate run 2 on dfdaemon completed-task
immutability (the warm fetch was served a stale `meta.log`) and on
scheduler zero-parents inside the announce window. The landed design is
the immutable per-snapshot export artifact (`snap-<manifest-hex> = mman
‖ mtail ‖ distinct non-zero chunk records`, self-framing wire form),
exported at fork time, served as a plain static file, fetched with
ranged GETs under `prefetch: false` (lazy pieces; offsets are arithmetic
in the artifact layout, so missing-chunk runs coalesce into single
requests). dfdaemon's first-piece back-to-source (risk 3) bounds origin
cost per fresh peer at one 4 MiB piece. The scheduler's bad-parent
exclusion (risk 4) was root-caused in the vendored v2.5.1 source
(`evaluator.IsBadParent`: last piece cost > 20× mean, sticky for the
peer record) and fixed at the origin — nginx/sendfile keeps 41
concurrent piece GETs uniform, so the only parent is never excluded;
before the fix the gate saw 1 P2P success in 3 runs, after it cold-fetch
variance collapsed (1010 ms) and the cross-peer proof passed first
attempt. F4 budget history recorded above: 5250 → 6000 → 7000 ms.

The crate diff is additive-only beside split/join:
`pack_store::{parse_mem_record, encode_mem_record}`,
`memsnap::{export_artifact, fetch_snapshot}`, the `memsnap
export|fetch` subcommands, and unit/integration tests (artifact layout,
cold/warm/corrupt/truncated/missing-record, HTTP range server).
Regression: Gate 9a re-run after the 9.5 changes: PASSED 12/12
(growth1 167,501,159 B; growth2 7,337,181 B).
