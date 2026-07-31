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

### Origin model: no push, ranged pull

The source's store directory is the origin — no upload step, no new
artifact. An HTTP static server on the source host serves the store dir
(gate: `python3 -m http.server`; production: the runtime's store
server — integration work, recorded). The dfdaemon proxy config gains
one rule so memsnap URLs route via P2P exactly like nydus blob GETs:

```yaml
proxy:
  rules:
    - regex: 'blobs/sha256.*'   # existing: nydus blob GETs
    - regex: '/memsnap/'        # new: memory-snapshot fetch (meta.log, mem.pack)
```

(gate origin maps `/memsnap/` → the source store dir; the origin path
layout is the orchestrator's contract, not the store's).

### The fetch protocol (`memsnap fetch <manifest-hex> --source <base-url> <store>`)

1. **GET `<base>/meta.log`** (whole, through the dfdaemon proxy) → parse
   IndexMem envelopes with the store's own parser → the source's
   hash → (offset, len) table. Torn tail tolerance applies (prefix rule).
2. **Range-GET the manifest record** (its offset from the table) →
   frame + checksum + re-hash == the requested manifest hash → decode.
3. **Collect the record set**: the manifest body itself, its
   `tail_hash`, and every non-zero chunk hash (v2 bitmap walk).
4. **Dedup locally**: drop every hash the target store already holds
   (`MemStore::contains`).
5. **Range-GET each missing record** from `<base>/mem.pack`
   (`Range: bytes=offset..offset+record_len-1`, through the proxy) →
   frame + checksum + re-hash → `write_record` (appends + buffers
   IndexMem). Serial for the gate; pipelining is an optimization, not a
   semantic.
6. **`commit()`** — the Phase 9a durability rule unchanged (fsync
   mem.pack → flush IndexMem → fsync data.pack → fsync meta.log).

Then the existing Phase 9a path runs locally: `memsnap join` →
regenerated stream → children boot with `-incoming`. Correctness is
end-to-end: every adopted record is checksum- and re-hash-verified, and
the guest-visible proof is Gate 9a's unchanged (RAM marker sha256 +
Gate 6 memory↔filesystem consistency on the fetched children).

The FS half of the fork is untouched: the pack still transfers as in
Gate 8 (bundle copy; FS layering already dedups structurally).

### What 9.5 is NOT (scope fence)

- No changes to the fork's capture side (stop/migrate/cont) or to QEMU,
  the daemon, or vendored code. The only config change is the dfdaemon
  proxy rule (gate-owned).
- No OCI/registry involvement for memory (recorded why above).
- No runtime COW (9b); children still restore to private RAM on the
  target.
- No FS-pack fetch redesign (D4's pack copy stands; it is small and
  structurally deduped).
- No push-side delta protocol (nothing is uploaded — the origin serves
  the live append-only file; appends between a fetch's steps only grow
  the tail, which the prefix rule tolerates).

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
- **F4 (latency)**: end-to-end stop→last-child-verified ≤ 5250 ms
  (Gate 8 B6's budget) including split, fetch, join, and restore.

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

1. **Proxy rule behavior for non-registry URLs** — the fabric's P2P
   routing is proven for `blobs/sha256.*`; a static-file rule is the
   same mechanism (back-to-source task + piece cache) but must be
   demonstrated in the gate before the budgets mean anything. Mitigation:
   the gate's first phase is a smoke fetch with origin-byte accounting;
   if P2P routing refuses the URL class, fall back to direct origin
   fetch (correctness unaffected; the transport-dedup claim narrows and
   is recorded).
2. **Racing appends on the live origin** — meta.log/mem.pack grow during
   a fetch; the prefix rules tolerate it, and the manifest's records are
   all behind committed envelopes. A fetch that lands mid-append of the
   *next* snapshot simply never names those records.
3. **Piece-boundary waste** — ranged GETs share MiB-sized pieces; the
   first and last record of a fetch set may pull a partially-unneeded
   piece. Bounded at < 2 pieces per contiguous run; recorded if
   measurable, not budgeted (F2's 5% absorbs it).
4. **Origin availability** — the source host must serve the store until
   all targets fetch; joins the recorded cross-layer GC/liveness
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

(To be stamped when landed.)
