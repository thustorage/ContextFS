# Phase 17 — targeted reducers: fsync serve path + opendir snapshot cache

Phase 16's Dig A (baselines-config.md §4i) turned the §4b residual into a
per-op budget table. The pytest step (156–157k FUSE ops, tight across
reps) spends its in-daemon serve time on exactly two opcodes, per the
full per-op delta (`census_join.py` internals, 2026-08-15):

| op | count (3 reps) | serve ms (3 reps) | µs/op | share of step Σserve |
|---|---|---|---|---|
| fsync | 388 / 388 / 387 | 2337 / 3820 / 5507 | 6024 / 9846 / 14231 | 48 / 60 / 69% |
| opendir | 4132 / 4125 / 4113 | 1077 / 1108 / 1044 | 261 / 269 / 254 | 22 / 17 / 13% |
| (next) lookup | ~38.8k | ~500 | ~13 | 6–10% |
| (next) readdirplus | ~3.7k | ~340 | ~91 | 4–7% |

fsync + opendir = 71 / 77 / 82% of pytest-step serve time (the §4i
"≈60%" was the conservative pre-table figure; this table refines it).
The two targets have opposite noise signatures:

- **fsync: count is deterministic (388 ±1), per-op latency grows
  6.0 → 9.8 → 14.2 ms across the interleaved reps.** A deterministic
  op count with drifting per-op cost is host-I/O-bound, not
  mechanics-bound — each fsync costs 2 × `sync_data` (data.pack +
  meta.log, pack_store.rs:1232) against the ext4/NVMe sandbox store.
  Hypothesis to *test* (17-F1), not assume.
- **opendir: tight (1044/1077/1108 ms) — pure in-daemon algorithmics.**
  `dir_snapshot` (vfs.rs:3037) rebuilds the merged child list +
  per-child attrs + node allocation on every one of the 4.1k opendirs,
  over a tree that barely mutates between re-opens.

Phase 15/16 ordering lesson applies: measure-first, decision rule
pre-registered, no structural build on a guess. WRITEBACK_CACHE is
re-examined against this table and parked with evidence: its win class
is write aggregation, and the step's write side is 3320 ops / 6 ms /
1.4 MB — nothing to aggregate; it would not touch the guest-determined
fsync count either.

## Goal

Four work items, in dependency order:

- **17-M (record-only):** census stage sub-timers sharpening the two
  targets — fsync splits persist_stage vs tier2_fsync (plus pending-set
  size and bytes-appended-since-last-sync), opendir splits
  merged_children / probe+attrs / identity+alloc / pins.
- **17-F1 (config cell, no daemon code):** sandbox store on tmpfs
  (`AGENTVFS_FC_STORE_BASE`) — the decision cell that splits
  durability-I/O-bound from mechanics-bound for the fsync half.
- **17-F2 (opt-in code, OWNER SIGN-OFF REQUIRED):** deferred Tier 2
  group commit — `AGENTVFS_DEFER_FSYNC_MS=N` makes
  fsync/fsyncdir/O_SYNC-write return after the Tier-1 persist; a
  flusher thread syncs the pack every ≤N ms. Changes a documented
  Phase 4 durability tier; default stays synchronous bit-for-bit.
- **17-O (semantics-preserving code):** per-dir opendir snapshot cache
  with version-keyed invalidation at the enumerated mutation funnels.

Ceiling math (pre-registered, so the result reads against a stated
frame): a perfect run leaves ~1.4 s/step of serve (the residual ops
table above: 1411/1438/1395 ms), so the pytest step wall moves at most
19.4–22.9 → ~16–16.5 s (serve time is guest-blocking, so the serve
delta is an upper bound on the wall delta) and the residual vs
agentenv's 7.41 s narrows from ~3.3× to ~2.2× — the remainder being
the transport + guest-kernel per-op half, which is block-hybrid's
already-measured ~7 s/step ceiling. Phase 17 does not close the
residual; it removes the daemon's half and re-sizes the block-hybrid
decision with final numbers.

## Scoping verdict (what exists, what's missing)

- **Census infra: exists.** Phase 16's `census.rs` OpTimer pattern;
  stage timers are a small armed-only extension of the same tables,
  sampled into the same JSONL (`stages` object), joined by a
  `census_join.py --stages` mode.
- **fsync path: fully mapped.** `fsync` (vfs.rs:4811) = `flush` (:4783;
  `persist_stage` :2777 when dirty) + `tier2_fsync` (:2869) →
  `ObjectStore::fsync_pending` (object_store.rs:685) → pack:
  `sync_data` on data.pack then meta.log (pack_store.rs:1232), whole
  append mutex held across both. The pending-empty fast path already
  exists (fsyncdir's 22–49 ms total over 387–388 calls proves it:
  same `tier2_fsync`, ~0.06–0.13 ms/op when the preceding fsync
  drained pending). O_SYNC writes share the path (:4776) but are not
  in play (3320 writes @ 1.9 µs). fsync+fsyncdir counts match
  (388/388) — the guest pattern is an atomic-replace loop
  (write tmp, fsync file, rename, fsync dir); 421 renames concur.
- **opendir path: fully mapped.** `opendir` (vfs.rs:5167) =
  `dir_snapshot` (:3037) = `merged_children` (:2966: WorkingTree range
  seek + single-pass RAFS dirent walk, Phase 7.5) + per-overlay-child
  `read_attrs_opt` (a pack pread each) + identity-lock revalidation +
  `get_or_alloc` per child + one `open_handle` pin per entry.
  `readdirplus` (:5232) consumes the snapshot by nodeid (Phase 7.5
  fast path); it stays as-is.
- **Mutation funnels: enumerable.** Every child-set mutation resolves
  the parent node first and funnels through `wt.upsert` / `wt.remove`
  / `hide_path` (:2884): create, mkdir, unlink, rmdir, rename (both
  parents), link, symlink, mknod. Tree-wholesale swaps (commit,
  rollback, restore) go through the checkpoint/rollback paths — one
  epoch bump covers them.
- **Harness: exists.** Sandbox store at `/mnt/disk/asfc/<pid>/store`
  (adapters_fc.py:105,273; ext4 on NVMe). Knobs ride env → adapter
  (the `AGENTVFS_FC_*` precedent); `census-ab.sh` is the 3+3
  interleaved template; `census_join.py` the join. Store du at
  checkpoints ~2.6–2.8 GB — tmpfs sizing note for 17-F1.

## Design

### 1. 17-M — stage sub-timers (record-only)

- `census.rs`: per-stage `{count, total_ns, max_ns}` tables nested
  under `Op::Fsync` and `Op::Opendir`, armed-only (same
  one-branch-when-disarmed discipline as Phase 16); sampler gains a
  `stages` object; `census_join.py --stages` prints the split.
- fsync stages: `persist_ns` (flush's persist_stage), `tier2_ns`
  (the two `sync_data` calls), plus gauges: pending-set size and
  bytes appended since last successful sync (names the per-fsync
  payload).
- opendir stages: `merged_ns` (merged_children), `probe_attrs_ns`
  (per-child read_attrs_opt + child_identity), `alloc_ns`
  (identity-lock revalidation + get_or_alloc), `pin_ns`.
- Optional identification cell (record-only): one in-guest
  `strace -f -e trace=fsync,fdatasync` run of the pytest step to name
  the 388-fsync source (git object writes and sqlite both fit the
  fsync+fsyncdir pair shape). Informs whether 17-F2's win generalizes
  past this suite; not on the critical path.

### 2. 17-F1 — tmpfs-store decision cell (config only)

- `adapters_fc.py`: `AGENTVFS_FC_STORE_BASE` env overrides the sandbox
  base (default `/mnt/disk/asfc`). Pointing it at a tmpfs (sized
  ≥ 8 GiB: store du ~2.8 GB + sandbox scratch) moves store durability
  I/O off the disk; blobcache and guest RAM are untouched.
- Run: `census-ab.sh` with the override on both arms (the interleave
  stays the §4f drift control), census armed.
- Reading: fsync serve collapsing to <5% of step Σserve on tmpfs ⇒
  the fsync half is host durability I/O, full stop — the in-daemon
  levers are 17-F2 (semantics change) or the tmpfs config itself
  (deployment lever, recorded as such). Not collapsing ⇒ mechanics
  (append-mutex hold across `sync_data`, pending-snapshot clone) ⇒
  root-cause with the 17-M stage numbers before building anything.

### 3. 17-F2 — deferred Tier 2 group commit (opt-in; sign-off gate)

- `AGENTVFS_DEFER_FSYNC_MS=N` (env, census-style arming — no nydusd
  arg plumbing): fsync/fsyncdir/O_SYNC-write do the Tier-1 persist
  (persist_stage + WorkingTree commit) and return; a flusher thread
  calls `tier2_fsync` every ≤N ms (the pending-empty fast path keeps
  it free when idle). Tier-3 checkpoint and `destroy()` do a
  synchronous `tier2_fsync` first and rendezvous with the flusher
  (the Phase 15 quiesce-flag pattern), so checkpoint semantics are
  unchanged.
- Contract edit (Phase 4 tiers + docs): under the opt-in, Tier 2
  reads "bytes ordered into the store within ≤N ms"; default N=0 is
  today's synchronous semantics bit-for-bit. Crash honesty: a
  daemon/host crash can lose ≤N ms of fsync-acknowledged appends;
  recovery-truncate already bounds torn tails, and the WorkingTree
  was never crash-durable (Tier 3 is the tree-durability boundary),
  so the widened window is byte-level only. The knob ships opt-in
  forever; the record states both numbers (sync vs deferred).
- Expected effect: fsync op ≈ persist_stage alone (~50–100 µs) ⇒
  388 × ~0.1 ms ≈ 40 ms vs the current 2.3–5.5 s; the disk cost
  moves to the flusher thread, off the guest critical path.
  Checkpoint wall grows by one pack sync — noise against 1.3–2.5 s.

### 4. 17-O — opendir snapshot cache (semantics-preserving)

- Each dir Node gains `dir_version: AtomicU64`; the mount gains a
  global `tree_epoch: AtomicU64` bumped by commit/rollback/restore.
  Cache entry on the node: `(dir_version, tree_epoch,
  Arc<Vec<DirSnapEntry>>)`; hit when both counters match.
- Invalidation funnels: every child-set mutation (create, mkdir,
  unlink, rmdir, rename — both parents, link, symlink, mknod) bumps
  `dir_version` on the *resolved parent node* — node-keyed, so dir
  renames need no extra work (Phase 14 identity). setattr/setxattr
  are excluded with proof: the snapshot's `type_` comes from
  `dt_from_mode`, which reads only the immutable file-type bits.
  copy_up is the build-time open question: if the Base→Overlay flip
  preserves (nodeid, type_) — the Phase 14 re-point — the cached
  entry stays valid and copy_up does not bump; verify in the
  inode-table re-point code, bump if not.
  **Resolved at build (2026-08-15): copy_up flips `Backing` in place —
  nodeid and type_ are preserved (inode_table.rs `Backing` doc), so
  copy_up does NOT bump. Pinned by
  `opendir_cache_content_churn_and_copy_up_keep_valid`.**
- Pins: the *cache* holds one `open_handle` pin per entry (the same
  non-lookup ref opendir takes today — kernel forget accounting
  untouched), released on invalidation/eviction; each opendir handle
  still takes its own per-entry pins. Without the cache pin, a
  child node could drain to zero refs between snapshot build and
  reuse, and readdirplus's `table.get(nodeid) → None` would silently
  skip a live entry.
- Staleness contract: unchanged in kind. Today's contract already
  tolerates a snapshot stale vs a concurrent mutation within one
  open handle; the cache extends the same staleness across opendirs,
  bounded by the version check at every reuse — a mutation between
  opendirs always bumps, forcing a rebuild. Strictly fresher than
  the guest's own 1 s dcache TTL on lookups.
- Landing mode: opt-in (`AGENTVFS_OPENDIR_CACHE=1`) for the dig;
  default flip is a separate owner decision after the numbers,
  exactly the release-nydusd precedent (§4d). Cache hit/miss joins
  the census `stages` object so the dig reports the hit rate.

### 5. Decision rule (pre-registered)

- 17-F1 runs first (no code). tmpfs fsync serve <5% of step Σserve ⇒
  durability-bound: 17-F2 is the only in-daemon fsync lever (owner
  call) and tmpfs-store is recorded as the latency-sensitive
  deployment config. Not collapsed ⇒ mechanics-bound: root-cause
  inside `tier2_fsync` from 17-M numbers; no F2 build.
- 17-O ships iff the dir-listing oracle is byte-identical
  armed/unarmed, gates 2/4 dir cells stay green, and the Dig shows
  opendir serve −≥70%.
- 17-F2 (if approved) ships iff its contract tests are green
  (early-return, flusher bound, checkpoint-quiesce, crash cell) and
  the Dig shows fsync serve −≥80% on the disk store.
- Claims discipline: serve-time claims ride the census numbers
  (deterministic workload, tight); step-wall claims only beyond the
  §4f 30% band.
- Success frame restated: Σserve → ~1.4 s/step, pytest step →
  ~16–16.5 s, residual → ~2.2×, remainder = transport + guest-kernel
  per-op = block-hybrid's measured ~7 s/step ceiling. Phase 17's
  output is that final sizing, recorded in §4j.

### 6. gate17 (draft)

- C1: 17-M disarmed bit-for-bit (no stage tables allocated, one
  cold branch) — the Phase 16 census discipline, unit-asserted.
- C2: cache unit cells — invalidation at each funnel
  (create/unlink/rename-both-parents/copy_up/hide_path/commit),
  Arc reuse across opendirs, pin balance (cache pin + per-handle
  pin; releasedir and invalidation paths), hardlink-group dirs
  (duplicate nodeids pin once per entry — the existing rule).
- C3: dir-listing oracle dig — deterministic in-guest walk
  (`find | sort | sha256sum`) byte-identical armed vs unarmed;
  gate16's op-count oracles stay valid unchanged (the cache cuts
  per-op cost, never op count).
  **Landed note (gate17, 2026-08-15): the op-count EQUALITY clause did
  not survive contact — the guest kernel's readdir-vs-readdirplus pick
  and opendir issue rate vary run-to-run (121 vs 127 opendirs across
  two UNCACHED cells of the identical dig). gate17's C3 asserts the
  in-guest recursive-listing hash identical across arms plus a
  cache-engagement gauge (hits ≥ 100); op counts are printed
  record-only — the gate16 ">=, never ==" rule.**
- C4 (F2 only): unit cells — fsync returns before sync, flusher
  covers within N, checkpoint flushes synchronously first; crash
  cell — SIGKILL the daemon mid-window, store recovery-truncates
  clean and remounts consistent.
- C5: overhead A/B — the gate16 synthetic 12 cs = 12 cs dig on the
  new build.
- C6: the Dig — `census-ab.sh` on the reduced build; the §4j
  budget-table delta (fsync ms, opendir ms, Σserve, step wall)
  against the §4i numbers.

## Correctness invariants

- Every new knob defaults OFF: `AGENTVFS_DEFER_FSYNC_MS=0` and an
  unset `AGENTVFS_OPENDIR_CACHE` are bit-for-bit today's behavior;
  17-M is census-armed-only. gates 2/4/9d run the default path and
  must stay green untouched.
- No store-format, snapshot-format, or state-blob change; F2 changes
  flush *timing* only, never record content.
- The cache never serves a snapshot across a version/epoch mismatch
  (fail-closed: any doubt rebuilds — the rebuild path is today's
  code verbatim).
- F2's flusher never reorders the pack fsync rule (data before
  meta); checkpoint and destroy stay synchronous-first.
- Marker channel, DAX, hugetlbfs, and multi-queue paths untouched;
  the census composes with all of them as before.

## Non-goals

- No WRITEBACK_CACHE revisit (evidence-parked above: the write side
  is 3320 ops / 6 ms / 1.4 MB per step; fsync count is
  guest-determined).
- No lookup/getattr/flush op-count reducers: the TTL class was
  probed and ruled out (§4b, `AGENTVFS_FC_FUSE_TIMEOUT`); flush is
  0.9 µs in-daemon already. Their share is transport-side — the
  block-hybrid decision, which Phase 17 re-sizes but does not build.
- No fuse-backend-rs / vhost-user-backend patches; no guest-kernel
  patches; no benchmark-workload changes (the 388-fsync source is
  identified for the record, not optimized away).

## Records plan

- baselines-config.md §4j: the 17-F1 cell table, the Dig delta table
  vs §4i, knob-table rows (`AGENTVFS_FC_STORE_BASE`,
  `AGENTVFS_DEFER_FSYNC_MS`, `AGENTVFS_OPENDIR_CACHE`), §5 reproduce
  lines.
- explore.md: Phase 17 bullet + progression line (scoped now, landed
  state after gate17).
- This spec synced to the landed state post-gate17 (the Phase 16
  convention).

## Open questions

- copy_up identity preservation for cached snapshot entries —
  resolved at build time from the inode-table re-point code (bump on
  doubt). **Resolved: preserved; no bump (see §"Design" 4).**
- The 388-fsync guest source (optional strace cell) — record-only;
  informs how far 17-F2's win generalizes past this suite.

## Landed companion fix (2026-08-15, not in the original scope)
The phase's new proptest seed exposed a **pre-existing Phase 14
identity collision**: `derive_inode_id(ZERO_HASH, path)` was shared by
every ZERO-content mint, so `mknod fifo /d; rename /d /c; mkdir /d`
aliased the fifo's live node as the new dir's node (the second rename
then moved the fifo to `/c/b` and synthesized a phantom `/c` Tree —
caught by the model readdir oracle; reproduced on the pre-Phase-17
tree, so not a Phase 17 regression). Fix: kind-tagged derivations —
`derive_dir_inode_id` / `derive_special_inode_id` (attrs.rs) — wired
through mkdir, mknod, ensure_ancestors, rename_dir anchors, copy_up,
ingest, and the v3 migration; content-carrying entries keep the
untagged formula bit-for-bit (derive_inode_id is untouched).
Regression pinned in tests/vfs.rs
(`rename_special_dir_no_identity_alias`) + the persisted proptest
seed. Remainder (recorded in attrs.rs, Phase 14-followup design
decision): two SAME-kind ZERO-content creations at one path with the
first renamed away in between still collide — closing that needs a
non-reverting mint input with its own rollback/re-synthesis trade-offs.

## Outcome (landed 2026-08-15; gate17 22/22; baselines-config.md §4j)

- **17-M**: stage sub-timers landed (census `stages` object;
  `census_join.py --stages`). First product: the opendir split
  (probe_attrs 47% / alloc 30% / merged 20% / pin 1% of the real
  dig's opendir serve) — which redirected the opendir reducer from
  17-O to 17-A mid-phase.
- **17-F1 (decision cell)**: durability-bound, confirmed end-to-end.
  tmpfs store: 388 fsyncs → 5 ms (13.8 µs/op) vs 2.3–5.5 s on disk;
  pytest step wall 19.4–22.9 → 16.5–16.7 s; Σserve → 2.3–2.4 s.
- **17-F2 (owner-approved 2026-08-15)**: landed opt-in
  (`AGENTVFS_DEFER_FSYNC_MS`; contract rider in
  docs/design/agent-state-as-a-file.md §4.2). Disk store: fsync serve
  2.6–3.2 s → 4–10 ms/step; pytest step medians 20.1 → 17.1 s;
  checkpoints 1.27–1.37 s both arms. gate17 C4: early-return 21 µs,
  commit intact, mid-window SIGKILL recovery-open.
- **17-O**: −90% on the synthetic sweep dig, but a 65% hit rate on
  the real one (4.6k creates+mkdirs/step keep bumping the hot dirs)
  → −8…−18% opendir serve. Fails the pre-registered −70% ship bar;
  stays opt-in, default off (the Phase 15 outcome class).
- **17-A (added on the 17-M evidence)**: hash-keyed memo of immutable
  attrs blocks. Real dig: 98% hit rate, probe_attrs −67%, opendir
  serve −32% unconditional.
- Net: Σserve 4.8–7.9 → 2.7–2.9 s measured (17-F2 alone), ~2.4–2.6 s
  stacked with 17-A (extrapolated, not dug together). Residual vs
  agentenv's 7.41 s ≈ 2.3× — the transport + guest-kernel per-op
  half: block-hybrid's measured ~7 s/step ceiling. The §4i decision
  point now reads against final numbers.
