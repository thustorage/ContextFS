# AgentVFS Phase 9.7: Cross-Host Serve — Fault-Driven Memory Fetch (9b × 9.5)

- Status: proposed 2026-08-01 (pre-implementation; budgets below are frozen
  before the first gate run)
- Date: 2026-08-01
- Parent: `docs/explore.md` Phase 9b section ("cross-host serve" next-work
  item); Phase 9b spec (uffd-served lazy restore); Phase 9.5 spec
  (cross-host memory fetch)
- Builds on: Phase 9b (join --light, memsnap serve, ptrace uffd injection,
  clawback), Phase 9.5 (immutable export artifact, RangeSource, Dragonfly
  lazy pieces), Phase 9a (mem.pack, manifests), Phase 8 (fabric)

## Context

Phase 9b made restore lazy **on one host**: the child boots from a page-less
stream and its RAM arrives page-by-page over userfaultfd from the local
CAS image (run 16 of record: 9.4 MB served of a ~170 MB image, child RSS
9.6 MB vs heavy 113 MB). Phase 9.5 made the memory image's **transport**
dedup: a target range-fetches only the records its mem.pack lacks from an
immutable export artifact through the Dragonfly fabric.

But 9.5's fetch is still **eager and whole-snapshot**: the target pulls the
snapshot's full distinct-chunk set (~artifact-sized) before the first child
boots. The composition this phase lands is the overlaybd-for-RAM shape:
**the guest on host B starts running before its RAM has fully arrived
anywhere on host B** — each uffd fault that misses the local store fetches
its chunk (coalesced, content-verified) from the origin's artifact through
the local dfdaemon proxy, adopts it into the target store, and serves it.
The target store warms exactly with the guest's working set; a warm
re-serve on the same store fetches almost nothing (finding F3). Whether
the *second host* rides the first host's cached pieces was an open
question at design time — answered by run 3: **no at fault granularity**
(finding F1: dfdaemon skips the scheduler for sub-piece ranges; the
second host goes back-to-source per piece, correct and pieces-bounded).

The design hook is already one function: `serve_loop`'s
`store.read_record(CHUNK_TAG, h)` (memserve.rs:515) and the identical call
in `clawback` (memserve.rs:419). Both become a `ChunkSource` trait with a
local implementation (today's behavior, gate9b unchanged) and a fetching
implementation (this phase).

## Verified facts (checked 2026-08-01)

- **The artifact layout makes chunk offsets arithmetic**
  (memsnap.rs:756-790): `snap-<manifest-hex>` = mman record ‖ mtail record
  ‖ distinct non-zero chunk records in first-appearance order, each in its
  self-framing wire form; chunk records are fixed-length
  (`CHUNK_RECORD_LEN = 4126`, memsnap.rs:749). The chunk at index *i* in
  `distinct_chunk_order(manifest)` sits at `header_len + i × 4126` with
  `header_len = len(mman record) + len(mtail record)` — computable locally
  once the prefix records are in the store. This is exactly how
  `fetch_snapshot` computes its ranges (memsnap.rs:847-856).
- **Fetch verification is already right for adoption**
  (memsnap.rs:889-912): every fetched record slice is frame-checked,
  checksum-verified, and re-hashed (`blake3(tag ‖ body)` must equal the
  manifest's entry) before `write_record` — a malicious or corrupt fabric
  cannot inject page content.
- **A fresh fetch target needs no preparation — via the CLI, not
  MemStore.** *(Corrected 2026-08-01 after gate run 2: this line first
  claimed "`MemStore::open` self-creates an empty store" — wrong; that
  was PackStore's `ensure_open` (pack_store.rs:559-582). `MemStore::open`
  opens the mem half of an EXISTING pack store: it requires the `version`
  file (pack_store.rs:1354) and creates mem.pack/meta.log lazily only
  behind that guard — gate run 2 died here, `memsnap: No such file or
  directory`.)* `memsnap serve --fetch` therefore creates a root that
  does not exist at all as a pack-layout store (mkdir + version); an
  existing root keeps the layout guard.
- **memsnap-process writes to mem.pack/meta.log beside a running nydusd
  are already the proven shape**: Phase 9a's split runs against the live
  parent store; IndexMem envelopes in meta.log are kind-3-tolerated by FS
  recovery (pack_store.rs:455-457) and re-harvested by MemStore's own open
  (pack_store.rs:207-209). FetchingChunks' writes are the same shape. The
  FS layer never reads mem.pack (gate9-5-memfetch.sh:831).
- **9.5's fabric behavior is measured**: dfdaemon proxy with
  `prefetch: false` pulls only the pieces a ranged GET touches (4 MiB
  pieces); a fresh peer's first single-piece range goes back-to-source,
  every multi-piece range rides the seeding peer via the scheduler
  (gate9.5 run-3 finding, check 4 budget `origin requests <= 2`).
- **The serve's two store readers are serialized by construction**:
  `serve_child` spawns the serve thread before `qmp_migrate_incoming` and
  runs `clawback` on the main thread after the load completes
  (memserve.rs:790-843). Both may fetch. One `Arc<Mutex<…>>` resolver,
  one MemStore writer: no concurrent-write hazard.
- **uffd gives no retry semantics**: an unanswered fault stalls the
  faulting vCPU; closing the uffd fd turns pending/future faults into
  SIGBUS. A fetch failure therefore must be retried in-place (bounded)
  and is fatal after that — the guest stalls, never receives fabricated
  content (9b check 11's semantics, unchanged).
- **gate9b parses the serve's periodic stderr lines** (`served pages=N
  bytes=M`) for its B3 laziness measurement and never parses the final
  stdout `SERVED` line — so the periodic line format is frozen, and this
  phase's fetch accounting rides separate lines.

## Design

### `ChunkSource`: one trait, two implementations (memserve.rs)

```rust
pub trait ChunkSource {
    /// The record body (8-byte length prefix ‖ page) for a non-zero chunk
    /// hash. Never fabricates: an unresolvable chunk is an Err.
    fn chunk(&mut self, h: &Hash) -> Result<Vec<u8>>;
}
```

- `LocalChunks` — owns a `MemStore`; `chunk` is `read_record`. Today's
  behavior bit-for-bit (gate9b runs this path unchanged).
- `FetchingChunks` — owns a `MemStore` (read-write), a `RangeSource`, the
  artifact path, a hash→artifact-offset index built from the manifest
  (`distinct_chunk_order`, now `pub(crate)`), and a **coalescing window**
  W (default 32 records = 128 KiB + framing). On a local miss it fetches
  the maximal run of consecutive-in-artifact-order missing records starting
  at the wanted index, capped by W — one ranged GET, each record verified
  (`adopt`: frame + checksum + re-hash), written, `commit()`ed — then
  answers from the store. Sequential guest scans amortize to ~1 GET per W
  pages; random touches pay full price per page (recorded, Risk 1).

`serve_loop` and `clawback` take `&mut dyn ChunkSource`; `serve_child`
takes one `Arc<Mutex<Box<dyn ChunkSource + Send>>>` shared by the serve
thread and the clawback call. `ServeStats` is unchanged; FetchingChunks
keeps its own counters (batches, records, bytes, retries) logged per batch
on the serve's stderr (`fetch batch …`) and summarized by the CLI at exit.

### Pre-warm: manifest + tail eagerly, chunks lazily

The serve cannot map a single fault before it holds the manifest (page→hash
plan) and cannot verify the artifact prefix before it holds the tail. With
`--fetch`, the CLI therefore runs `fetch_prefix` first — the prefix half of
`fetch_snapshot` extracted as a public function (probe 8 bytes → record
length → ranged GET → verify → adopt; skip-if-present) — then
`load_manifest` from the now-populated local store. This is the only eager
network traffic: two small records (~50 KB total for a 512 MB guest).

`fetch_snapshot` is refactored to `fetch_prefix` + its existing chunk half;
behavior is unchanged and guarded by the 9.5 hermetic tests.

### Fetch failure semantics

A failed ranged GET is retried in place with backoff (attempts: immediate,
+250 ms, +1 s, +4 s — covers a proxy hiccup, bounded at ~5.3 s per batch).
Exhaustion is fatal to the serve: the faulting guest stalls (uffd has no
retry; fd teardown delivers SIGBUS). Content is never fabricated. The
gate's kill-9 arm proves the stall-not-fabricate semantics over the fabric,
and a proxy-kill arm proves the bounded-retry-then-stall behavior.

### CLI (bin/memsnap.rs, back-compatible)

```
memsnap serve <lazy-block> <manifest-hex> <store-root>
      --qmp <sock> --ready <file> --stream <light-stream>
      [--fetch <artifact-url>] [--proxy <proxy-url>] [--fetch-window N]
      -- <qemu argv...>
```

The argument parser splits at `--` and walks flag pairs in any order (the
gate9b invocation parses identically). `--fetch` selects FetchingChunks
with `CurlSource { base: artifact-url's origin, proxy }`; `--proxy` without
`--fetch` is an error. Exit output: the existing `SERVED faults=… pages=…
bytes=…` line plus, when fetching, `FETCHED records=… bytes=… batches=…
retries=…`.

### The light stream's transport

The page-less stream is consumed by the child's QMP `migrate-incoming
file:` and must be a local file. It is not content-addressed (a derived
artifact of the manifest + store), so it travels as a plain static file
next to the artifact on the origin (`light-<manifest-hex>`), fetched by the
gate with one whole-file GET through the proxy. It does not match the
`/snap-` P2P rule (plain forward — small, once per target) and is counted
separately in the origin log.

### Gate 9.7 (scripts/gate9-7-crosshostserve.sh)

Gate 9.5's fabric, cloned and renamed (network gate97-dfnet
172.31.10.0/24; scheduler 172.31.10.2; origin 172.31.10.10 nginx serving
the parent store; peers 172.31.10.11/.12 with host proxies
127.0.0.1:4311/4312; `prefetch: false`; proxy rule `/snap-`). Gate 9b's
serve machinery and guest shape (64 MiB RAM marker, held-fd verify,
cooperative GO boundary; markers renamed G97_*).

Flow: parent to boundary → capture → split → export artifact + join
--light (both into the served store dir) → origin up → **cold arm (target
A, peer A proxy)**: fetch light stream; `memsnap serve --fetch … --proxy
…` with an EMPTY target store; guest resumes, verifies (held-fd +
fresh-open + marker sha256) → **warm arm (target A)**: kill child, re-serve
the same manifest on the same store; zero fetches expected → **cross-peer
arm (target B, peer B proxy)**: fresh empty store, serve through peer B;
origin /snap- requests ≈ 0 beyond the first-piece fallback → **death
arms**: kill -9 the serve mid-run (stall, never fabricate); kill the proxy
mid-run (bounded retry, then stall) → branch-isolation and store assertions
as in 9.5.

### Frozen budgets (before the first gate run; loopback-stamped latency)

The honest cost model, front and center: one fetch batch = curl subprocess
(~5–15 ms loopback) + dfdaemon hop + piece (cached after first touch) ≈
10–30 ms; W=32 amortizes sequential working sets to ≲1 ms/page, random
touches pay 10–30 ms/page. Expected cold working set ≈ 9b's (≈2.5k
clawback-touched pages + ≈2.3k served pages ≈ 150 batches ≈ 2–5 s), so:

| Check | Budget (cold, via fabric) | Local 9b equivalent |
|---|---|---|
| B1' spawn → ready | ≤ 60 000 ms | 510 ms |
| B2' cont → G97_VERIFY_OK | ≤ 60 000 ms | 113 ms |
| Origin /snap- requests (cold) | ≤ 24 (vs 41 for the whole artifact in 9.5) | — |
| Fetched bytes (cold) | ≤ 2 × (served + clawback-touched bytes) | — |
| Warm spawn → ready | ≤ 10 000 ms | same |
| Warm cont → verify, FETCHED records | ≤ 10 000 ms, ≤ 2 % of cold *(corrected after run 3 — was 0; guest page touches are not bit-exact deterministic: A2 touched 10 records A1 never did, all in one adjacent cluster — nondeterministic timer-dependent allocations, not an adoption failure; the other 7,104 were local)* | same |
| Cross-peer origin /snap- requests | ≤ 24 AND > 2 *(corrected after run 3 — was ≤ 2; see finding F1: sub-piece ranges skip the scheduler by design, so the second host goes back-to-source per piece)* | — |
| Laziness bound | served bytes ≤ 25 % of the image | 9.4 MB / 170 MB |

Budgets are targets frozen now; corrections land in this section with the
measurement recorded (house discipline), never silently.

## Findings (gate run 3, 2026-08-01)

- **F1 — dfdaemon skips the scheduler for sub-piece ranges.** Client
  v1.4.5 `Task::download` (dragonfly-client/src/resource/task.rs): *"If
  the range length is less than or equal to the min piece length,
  download the pieces from the source directly"* — `range.length <=
  MIN_PIECE_LENGTH` (4 MiB) ⇒ `download_partial_from_source`, no
  `announce_peer`. A 129 KiB fault batch (window 32 × 4 126 B) is always
  sub-piece, so every fresh host's serve goes back-to-source per piece:
  run 3 measured 22/22 origin /snap- requests from the cross-peer child,
  with peer B's dfdaemon logging `all pieces are downloaded from source`
  for each. 9.5's cross-peer win worked because its coalesced whole-
  snapshot runs were ≫ 4 MiB (scheduled, parents found). Consequence:
  **P2P fan-out for fault-granular fetch does not come from the dfdaemon
  proxy at this granularity.** Escape hatches (future work): fetch
  windows ≥ 4 MiB where missing-runs allow (engages `announce_peer` —
  untested here), the dfget download API, or a daemon-level prefetch
  task. The per-host origin cost meanwhile stays pieces-bounded (≤ 24
  requests for this workload), so N hosts cost N × pieces-touched.
- **F2 — whole-piece origin downloads.** Each back-to-source piece
  download pulls the full 4 MiB piece regardless of range size: run 3's
  cold arm adopted 29 MB in 7 114 records through 22 origin requests ≈
  ~90 MB of origin egress. The amplification is fabric-inherent (pieces
  are the transfer unit), recorded, not a defect.
- **F3 — warm-arm fetch trickle is guest nondeterminism.** The warm
  re-serve fetched 10 records in 3 batches — adjacent chunk offsets
  (35 579 405 / 35 583 531 = +4 126), pages the cold child never touched.
  Timer-dependent kernel allocations make each boot's post-resume page
  set slightly different; 99.86 % of the warm child's needs were local.
  The warm budget is therefore ≤ 2 % of cold, not 0.

## Risks

1. **Per-fault latency is the trade-off, stated plainly.** A cold 64 MiB
   marker read = 16k faults; at W=32 with sequential locality ≈ 500 batches
   ≈ 5–15 s loopback — versus 32 s at 2 ms/fault unamortized, and versus
   113 ms fully local. Lazy cross-host restore wins boot time and
   transferred bytes, loses first-touch latency. Read-ahead beyond W, a
   persistent HTTP client (curl subprocess per batch today), and fault
   concurrency are future work, explicitly out of scope.
2. **Risk-4-over-network** (9b spec risk 4): daemon-first touches of
   unserved pages zero-populate exactly as locally; the only change is that
   a served first-touch can stall a vCPU for a network round trip. The
   benign-by-virtio-buffer-semantics finding is unchanged.
3. **Serve death = stalled guest**, now with a network partition arm:
   bounded retry (≈5.3 s/batch) then fatal; the guest stalls, content is
   never fabricated. A production deployment would want a supervisor
   re-attaching a new serve to the same uffd — out of scope (uffd fd is
   not transferable across processes without re-injection; recorded).
4. **dfdaemon small-range behavior**: many ~128 KiB ranged GETs through
   the proxy. *(Resolved by run 3 — now finding F1: sub-piece ranges
   skip the scheduler by design; per-request proxy overhead measured at
   ~9 ms/batch amortized over the cold resume, 6 845 ms for ~700
   batches.)*
5. **Double-serve on one store**: two concurrent serves on one target
   store append duplicate (content-identical, content-addressed) records —
   benign by O_APPEND atomicity + last-wins harvest, untested; the gate
   gives each arm its own store (target A warm arm is sequential).
6. **Light stream is not P2P**: plain-forward whole-file GET, counted
   separately. Fine at its size (page-less); recorded so nobody reads the
   origin log wrong.

## What this phase does NOT claim

- No read-ahead/prefetch policy beyond the coalescing window W.
- No persistent HTTP client: one curl subprocess per batch (CurlSource
  reused; the proxy path keeps Dragonfly semantics identical to 9.5).
- **No P2P fan-out at fault granularity** (finding F1): the second host's
  serve goes back-to-source per piece; scheduler-engaging fetch modes are
  future work.
- No memory-aware GC (the adopted records are never reclaimed; that's the
  separate GC work item).
- No postcopy/fault-around, no re-capture policy, no one-serve-N-children.
- No cross-host FS lazy fetch: the FS half still travels as 9.5's pack
  copy. The composition claim here is memory-only.

## Implementation notes (as-merged, 2026-08-01)

1. **Gate 9.7 (run 4): GATE97_PASS 13/13.** Numbers: capture 1 242 ms;
   split 495 ms; export 429 ms (artifact 165 136 331 B; light stream
   1 898 774 B). **Cold arm (target A, empty store, peer A proxy):**
   spawn→ready 337 ms (budget 60 000 — light-stream GET + pre-warm +
   inject + load + clawback through the fabric); cont→G97_LIGHT_OK
   4 599 ms (budget 60 000; local 9b equivalent 113 ms); 7 090 records /
   29 253 340 B adopted against 9 437 184 B served of the ~176 MB image;
   origin saw 22 /snap- requests (budget ≤ 24; the whole artifact is 41
   pieces in 9.5). **Warm arm (same store, child A2):** 71 records
   fetched = 1.0 % of cold (budget ≤ 2 %, finding F3), resume 216 ms.
   **Cross-peer arm (fresh target B, peer B proxy):** 22/22 /snap-
   requests back-to-source — the check asserts the finding's shape
   (≤ 24 AND > 2), so a future dfdaemon that engages P2P for small
   ranges flags it. **Failure arms:** peer-B proxy kill → retries
   (250 ms/1 s/4 s) → "serve loop failed" ≤ 25 s, guest stalled, QEMU
   alive; serve kill -9 → stall; no fabricated content anywhere. Parent
   mem.pack byte-frozen since split.
2. **Runs 1–3, recorded openly:** run 1 died on a host-port collision
   (gate9.5's still-running fabric owned 127.0.0.1:8302 — gate97's
   scheduler no longer publishes a host port; it is only reached inside
   the docker network). Run 2 died instantly: `MemStore::open` requires
   the `version` file (the "self-creates" claim in Verified facts was
   PackStore's `ensure_open`, not MemStore — corrected there; the CLI
   now creates a nonexistent fetch root as a pack-layout store). Run 3
   passed 11/13 and produced findings F1–F3; the two budget lines were
   corrected in the frozen table with measurements (house discipline).
3. **This phase closes 9b's deferred-work item 4** ("cross-host serve:
   chunk reads behind a 9.5 RangeSource — not gated here"). The resolver
   is one trait (`ChunkSource`) with `LocalChunks` (9b behavior,
   unchanged — gate9b re-run 12/12 against the unmodified invocation)
   and `FetchingChunks`; `serve_loop` and `clawback` share one
   Arc<Mutex<…>> resolver (one MemStore writer, serialized per fault).
   `fetch_snapshot` is `fetch_prefix` + its chunk half; the 9.5 hermetic
   tests guarded the refactor byte-for-byte.
4. **Suite state**: `cargo test -p agentvfs` 206/206 (11 memserve tests
   — the 5 9b tests re-pointed at the resolver plus 6 new: coalesced
   batch + adoption + warm-zero, run-break at a present record, corrupt
   batch rejects and adopts nothing, retry-then-succeed, give-up after
   the bounded schedule, and the end-to-end serve_loop-fetches-on-fault
   uffd hermetic). clippy `--workspace --locked -D warnings` clean.
   Regressions: gate9b 12/12, gate9a 12/12, gate6 8/8.
5. **Deferred (recorded, not gated here):** scheduler-engaging fetch
   modes for P2P fan-out (finding F1's escape hatches — ≥ 4 MiB windows,
   dfget API, daemon prefetch task); a persistent HTTP client (one curl
   subprocess per batch today); read-ahead beyond W; memory-aware GC for
   adopted records; concurrent same-store serves (risk 5, untested);
   heavy-child-through-fabric (cost model is linear in pages touched).
