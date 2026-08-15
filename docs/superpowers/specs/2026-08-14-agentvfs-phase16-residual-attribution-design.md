# Phase 16 — §4b residual attribution dig (fs op census + mm fault census)

The §4b fs+mm residual (~3.3× on fs+mm-mixed suite steps vs agentenv,
which rides in-guest ext4 at null parity) has now survived five
refutations: FUSE entry/attr TTLs, memory backing/NPF (hugepages
collapse NPFs 31×, latency unmoved), blobcache warmth (prefetch ~7%
ceiling), data-plane round trips (DAX cold-boot A/B: cold ≈ warm,
20.66 vs 21.05), and queue serialization (Phase 15: synthetic 1.25×
SLOWER at N=4, real dig 74.2 = 74.2). Two suspects remain: (1) /testbed
small-file + metadata round trips — per-op path LENGTH, op count ×
per-op cost; (2) the mm side — post-restore uffd lazy-RAM serve stalls
during the mixed steps. Both are unmeasured: no dig has ever produced
a per-step budget for either. Phase 15's lesson is the ordering: the
last structural build landed correctness-green and perf-refuted. This
phase builds no reducer — it lands the measurement that picks the
suspect, with the decision rule registered before the first number.

## Goal

A permanent, off-by-default **census mode** on both suspect paths, plus
the digs that turn it into a per-step budget table:

- per fs-heavy step of the failing dig: FUSE op count by opcode,
  Σ in-daemon serve time, and uffd fault count / Σ fill time, joined
  exactly to step windows;
- the join compared against the step wall delta (agentvfs-fc vs null,
  agentenv-fc for reference) under the §4f rules (3+3 interleaved,
  null arm as drift control);
- a pre-registered attribution rule (§"Decision rule") whose outcome
  maps to the already-recorded next moves: block-hybrid hybrid-shape
  decision point (fs-dominated), restore-path mm levers
  (mm-dominated), or a new suspect class (neither).

Non-goal made explicit: the census is the deliverable; the reducers it
selects between are separate later phases.

## Scoping verdict (what exists, what's missing)

- **fs choke point: nothing to patch.** Every guest FUSE op passes the
  `AgentVfs` `BackendFileSystem` impl (`src/agentvfs/src/vfs.rs:5296`) —
  single root mount, base and overlay nodes both served in-layer since
  Phase 14's NodeKey split. A census shim wraps the op methods; no
  fuse-backend-rs change (the vendored crate's DAX patch series stays
  the only local patch). DAX-marked reads bypass FUSE by design and
  are absent from the census — that absence IS the §4g refutation, and
  the dig runs non-DAX like the record matrix.
- **mm choke point: exists.** The post-restore lazy-RAM path is
  `serve_fc` / `serve_fc_full` (`src/agentvfs/src/memserve_fc.rs:864`,
  `:886`) with fills through `resolve_fault` / `resolve_fault_extent` /
  `resolve_fault_granule` and the UFFDIO_COPY loop. Fault count, bytes,
  and fill latency hook there. The memserve is a separate host process
  from nydusd — its census stream is a separate file, correlated
  host-side (§3).
- **Step windows: exist but on the wrong clock.** replay_driver emits
  durable per-step records (`run/steps-log.csv`, idx/orig/lineage) and
  the harness times steps host-side — but in restored lineages the
  guest clock lags the host by minutes (the §4d lesson), so any
  guest-timestamp↔host-timestamp join is garbage. The join needs an
  in-band marker (§2); nothing else new.
- **Precedent for the instrumentation:** the §4d race dig ran
  path-scoped daemon tracing on the FC repro and rooted the release
  race with it — temporary, since removed. This phase lands the
  permanent, structured, reusable version.
- **Harness mechanics: exist.** cold-ab.sh / mq-ab.sh are the 3+3
  interleaved template; knobs ride `adapters_fc.py` env → nydusd args
  (the `--request-queues` precedent). The gate15 synthetic metadata
  dig (~8.6k ops, deterministic shape) doubles as the census
  correctness oracle — reused, not rebuilt.

## Design

### 1. Census core (`src/agentvfs/src/census.rs`, new)

- Per-opcode counter table: `{count: AtomicU64, total_ns: AtomicU64,
  max_ns: AtomicU64}`, indexed by FUSE opcode; plus per-mount
  aggregates. Compiled in always, armed by a flag; disarmed path is
  one predictable branch.
- Marker event log: `(seq, host CLOCK_MONOTONIC, payload)` appended
  in arrival order — the exact step-boundary record.
- Sampler thread (armed mode only): appends one JSON-lines snapshot
  of all tables every 250 ms with host monotonic + wall timestamps —
  intra-step burst resolution for long steps (pytest collection vs
  run).
- Output: one JSONL file per process, host-side, outside the CAS
  store (no fsync contract interaction, no GC interaction).

### 2. fs shim + in-band step markers (`src/agentvfs/src/vfs.rs`)

- Census timers as the first statement of every `BackendFileSystem` op
  method: `let _op_t = census::time(Op::X)` (read/write:
  `time_sized(Op::X, size)`, which also records requested bytes — the
  /testbed small-file question is count × size as much as count).
  Disarmed = one atomic load + branch, no clock read.
- **Marker channel:** a `setxattr` on the mount root with the magic name
  `user.agentvfs.census` is intercepted ahead of the tree path: the
  payload (`"begin <idx>:<orig>"` / `"end <idx>:<orig>"`) becomes a
  marker event, the op replies success, and nothing enters the tree
  (not committed, not visible to other branches — gate16 content-oracle
  asserts this). Chosen over a magic-path write: one op instead of a
  create/write/release dance, no fake-inode lifecycle, same in-band
  ordering guarantee. Arrival order through the FUSE channel IS program
  order, so the guest-clock skew never enters the join. Cost: 2 FUSE
  ops per step.
- Driver arming channel (the `asshape=` precedent): the adapter adds
  `ascensus=1` to the FC kernel cmdline when `AGENTVFS_FC_CENSUS=1`;
  guest-init.sh greps it and exports `AGENTVFS_CENSUS=1` for
  replay_driver, which emits the marker pair around each exec step
  (try/finally — a failed step still closes its pair). Marker emission
  is a compiled-in no-op when the env is absent, so the OFF arm of an
  A/B runs the same fixture bit-for-bit.

### 3. mm census (`src/agentvfs/src/memserve_fc.rs`)

- Counters in the serve loop and fill path: faults served, pages /
  granules, bytes, Σ fill latency, max; hugetlbfs granule fills count
  as one fill with 512-slot byte weight (the §4c shape).
- Same census core, separate JSONL file (separate process).
- Correlation: both streams carry host CLOCK_MONOTONIC; the fs
  stream's marker→host-time map is applied to the mm stream offline.
  Guest-stall semantics: a uffd fill parks the faulting vCPU, so Σ
  fill latency is an upper bound on guest-visible stall; with 2
  vCPUs, overlap is possible — the record reports both the stall sum
  and the wall delta and does not force attribution.

### 4. The digs

- **Dig A — budget attribution.** `fsdig8__pytest-5631` linear (the
  dig of the §4g/§4h A/Bs — fs-heavy steps, drop_caches variants),
  agentvfs-fc, census ON vs OFF, 3+3 interleaved per §4f (the OFF arm
  doubles as the census-overhead control; step walls from the OFF arm
  are the measurement baseline). null arm rides interleaved as drift
  control; agentenv-fc runs for the reference delta. Output: the
  per-step table — wall_agentvfs − wall_null vs Σfs serve time vs Σ
  uffd fill time.
- **Dig B — mm isolation (synthetic, fsdig9).** Constructed via the
  annotate.py pattern: checkpoint → rollback → one exec step that
  touches a fixed N MiB of anonymous memory captured in the snapshot
  (zero fs traffic). Measures uffd serve cost per GiB directly,
  independent of the suite — the mm side's ceiling number.
- **Dig C — census oracle.** gate15's synthetic metadata dig with
  census on: census op totals must match the dig's deterministic op
  count within tolerance (forgets/interrupts recorded separately);
  marker events present, ordered, paired.

### 5. Decision rule (pre-registered)

Per failing step class, `gap = wall_agentvfs − wall_null` (agentenv
delta recorded for reference):

- Σfs serve ≥ 50% of gap → suspect #1 confirmed: metadata/small-file
  round-trip count. Opens the recorded decision point: op-count
  reducers vs the block-hybrid hybrid shape (EROFS base incl.
  /testbed as CAS-chunk block image + virtio-fs agentvfs writable
  delta + guest overlayfs — explore.md "Block-hybrid (parked)"), with
  the census table sizing how much of the op count is /testbed.
- Σuffd fill ≥ 50% → mm side confirmed: restore-path levers (eager
  serve window at load, prefetch-at-restore) and the deferred
  page-cache-elision item move up the queue.
- Both < 50% → the residual is neither round-trip budget: guest-side
  per-op CPU / virtio overhead class. The census still pays for
  itself — every later probe reuses it — and the next suspects are
  recorded from the sampler's intra-step shape.

**Outcome (Dig A, 2026-08-14, baselines-config.md §4i):** boundary
landing, resolved by the split. Σfs serve ≈ 46% (median) of the gap —
just under the 50% threshold — but Σuffd is exactly ZERO on every
exec step, all reps, so the mm suspect is dead in-window and the
residual is measured as op count × per-op cost end-to-end: ~half
in-daemon (fsync + opendir ≈ 60% of serve time → targeted reducers:
fsync batching / Phase 4's deferred WRITEBACK_CACHE, opendir path)
and ~half in transport + guest-kernel per-op overhead (only
block-hybrid's in-guest cache removes that share). The "neither"
clause did not fire: the guest-side share is the same op-count
mechanism located outside the daemon, not a new suspect class.

## Correctness invariants

- Default OFF, bit-for-bit today's behavior: no sampler thread, no
  marker interception, counter branch cold. gate2/4/9d run on the
  default path and must stay green untouched.
- Marker writes never enter the CAS tree, never commit, never
  replicate (gate16 content oracle); rollback across a marker pair is
  a no-op by construction.
- Census writes are host-side plain files — no interaction with the
  store's `pending_`/fsync integrity boundary or the Phase 6 drain.
- Snapshot/state-blob formats unchanged; counters are runtime-only.
- The §4c hugetlbfs and §4g DAX paths are untouched; census composes
  with both (DAX runs simply show fewer READ ops — expected, not an
  error).

## Non-goals

- No reducer construction: no block-hybrid, no eager-serve, no
  prefetch-at-restore, no writable DAX — those are the phases this
  dig selects between.
- No perf budgets asserted — record-only, gate13's no-perf-budget
  convention.
- No fuse-backend-rs / vhost-user-backend patches (the shim lives in
  agentvfs's own impl).
- No production metrics pipeline — this is an off-by-default dig
  surface, not a telemetry feature.

## Files

- `src/agentvfs/src/census.rs` — new: counter tables, marker log,
  sampler, JSONL writer; process-global arming from
  `AGENTVFS_CENSUS_DIR` (env, not a nydusd arg — the daemon and memsnap
  both inherit it from the adapter's env with zero plumbing).
- `src/agentvfs/src/vfs.rs` — op-method census timers (32 methods) +
  marker interception in `setxattr` + `census::init("fs")` in
  `AgentVfs::new`.
- `src/agentvfs/src/memserve_fc.rs` — fault/fill counters at the two
  fill branches + fc_prefault; `census::init("mm")` in
  `serve_fc_listeners`.
- `benchmarks/agent-state/adapters_fc.py` — `AGENTVFS_FC_CENSUS` knob
  (default off): sets `AGENTVFS_CENSUS_DIR` to `<sandbox>/census`,
  adds `ascensus=1` to the kernel cmdline, archives the JSONL streams
  into `run/` at teardown.
- `benchmarks/agent-state/guest-init.sh` — cmdline grep → exports
  `AGENTVFS_CENSUS=1` for the driver.
- `benchmarks/agent-state/replay_driver.py` — begin/end marker pairs
  around exec steps (compiled-in no-op when unarmed).
- `benchmarks/agent-state/census-ab.sh` — Dig A driver (cold-ab.sh
  pattern); fsdig9 construction for Dig B.
- `scripts/gate16-attribution.sh` — new gate (below).
- `docs/explore.md`, `benchmarks/agent-state/baselines-config.md` —
  records (results land as §4i).

## Gate plan

New `gate16-attribution.sh` — **LANDED 2026-08-14, 17/17 PASS**:

- **C1 census correctness (the Dig C oracle role)**: an armed FC cell
  runs a deterministic 4-phase dig (create/read/rename/stat over a
  fixed 20-file set, entry/attr timeouts 0 so round trips are
  structural) with a static probe emitting the driver's marker shape.
  Asserts: census-fs JSONL exists with hello + snap lines, 4 balanced
  begin/end pairs, and per-op counts ≥ the workload's known minimums
  (≥, never == — kernel caching varies). Landed counts: create 20,
  rename 20, getattr 523, lookup 327, mkdir 1, read 40, write 20.
- **C2 marker channel isolation**: in-guest oracle (listxattr/getxattr
  on the mount root see nothing after the marker writes) + host-side
  store walk after a SIGUSR1 Tier-3 commit: workload intact, and the
  marker xattr name's bytes absent from the store (content-based — an
  attrs blob per created entry is legitimate post-Phase-14).
- **C3 overhead A/B**: the same dig census ON vs OFF, 3+3 interleaved
  — record-only, no budget (gate13 convention). Landed: on 12 cs vs
  off 12 cs medians, ratio 1.000 — below the synthetic dig's noise
  floor. The real-workload overhead control is Dig A's OFF arm.

Regression: cargo suite 330/330 (325 pin + 5 new census unit tests),
canonical clippy clean (`cargo clippy --workspace --locked --
-D warnings`). gates 2/4/9d untouched on the default path (census is
disarmed unless `AGENTVFS_CENSUS_DIR` is set — no production config
sets it).

## Risks / open questions

- Counter/clock overhead on the hot op path: two atomics + two
  CLOCK_MONOTONIC vDSO reads per op — µs-scale at 8.6k ops/step; the
  ON/OFF A/B is the assertion, and if it shows, the fs shim drops to
  count-only (latency via the sampler's deltas).
- Marker delivery vs early step failure: a step that dies before its
  `end` marker leaves an open window — the join treats unclosed
  windows as the failed step they are (steps-log rc confirms), never
  silently merges them into the next step.
- 2-vCPU overlap makes Σuffd an upper bound, not the stall — the
  pre-registered rule reports both bounds and does not force
  attribution; if the attribution lands on the boundary, Dig B's
  per-GiB ceiling is the tiebreaker input.
- The census sees the daemon side only. A "neither" outcome means
  guest-side cost (virtio per-op guest CPU, scheduling) — invisible
  to this instrumentation; named explicitly as the next probe class
  rather than squeezed out of this phase's data.
