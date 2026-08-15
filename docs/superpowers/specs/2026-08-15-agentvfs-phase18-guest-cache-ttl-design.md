# Phase 18 — guest-side entry/attr cache TTL decision cell

Date: 2026-08-15. Status: SCOPED (config-only dig; no daemon code change).
Parent records: baselines-config.md §4i (the op-count mechanism), §4k (the
re-attributed residual — in-daemon serve 12.7% of step wall; the residual is
153k FUSE ops/step × the transport + guest-kernel per-op half).

## Goal

The §4k re-attribution closed the daemon-serve reducer line: fsync+opendir
were 60% of serve, serve is now 2.22 s = 12.7% of the 16.2 s pytest step, and
zeroing the daemon entirely would still leave ~14 s ≈ 1.9× vs agentenv's
7.41 s. The residual is op COUNT × per-op transport/guest cost. Phase 18
tests the cheap lever on op count: the guest kernel's own dentry/attr
caches, currently held at **1.0 s** (`AGENTVFS_FC_FUSE_TIMEOUT` default, the
v6/v7 record's value — every Phase 16/17 dig ran at 1.0). Per-step cacheable
classes on the pytest step (§4k): lookup 38k (25%), getattr 19k (12%),
readdirplus in the mix — ≈37% of 153k ops are dentry/attr-cacheable in
principle. flush 21k (close-driven) and read 361 MB are not.

If a long TTL collapses the cacheable classes, the fs approach reclaims a
large slice of the residual without a block device; if it does not
(touch-once access pattern), the block-hybrid page-cache case weakens by the
same measurement (its cache absorbs the same re-access classes). Informative
either way — the 17-F1 decision-cell mold.

## Scoping verdict (what exists, what's missing)

Everything needed already exists; this phase adds a dig script and records.

- **The knob**: `AGENTVFS_FC_FUSE_TIMEOUT=<secs>` (adapters_fc.py
  `_fuse_timeouts`) sets BOTH `entry_timeout_secs` and `attr_timeout_secs`
  in the nydusd fs config, at boot (the `--instance` config) and at restore
  (the `_restore` config). Env-inherited in-process; no plumbing.
- **Daemon support**: `vfs.rs` validates finite non-negative timeouts and
  returns them in every reply (`reply_entry`/`reply_attr` sites);
  TTL-expired revalidation is a handled race class since gate14 (stale
  nodeids → ESTALE/re-resolve; the stash/pop mtime-skew fix).
- **The census**: unchanged from Phase 16/17; `census_join.py --stages`
  gives per-class op counts (deterministic, host-noise-free per §4i) and
  serve times.

Missing (deliberately, this phase): any daemon code change, any FUSE notify
implementation, any default change. The ship decision (raise the default or
set per-shape policy) returns here with the dig data and gets its own gate.

## Design

### 1. Arms and readings

fsdig8__pytest-5631 linear, 3 arms × 3 reps, round-robin interleaved (the
§4f rule), census armed on EVERY cell, and BOTH Phase 17 reducers on
(`AGENTVFS_DEFER_FSYNC_MS=50 AGENTVFS_ATTRS_MEMO=1`) — the current
best-known config, so a win stacks directly onto the §4k 16.2 s frame; the
reducers don't move op counts, so the count reading is uncontaminated.

- `t1`   — `AGENTVFS_FC_FUSE_TIMEOUT=1`   (control = today's default)
- `t30`  — `AGENTVFS_FC_FUSE_TIMEOUT=30`  (covers a whole pytest step)
- `t300` — `AGENTVFS_FC_FUSE_TIMEOUT=300` (covers the whole run)

Readings, in order of evidential weight:

1. **Primary (deterministic)**: pytest-step total op count and per-class
   counts (lookup / getattr / readdirplus / flush), t300 vs t1.
2. **Secondary (§4f-noisy)**: pytest-step wall medians, Σserve, whole-run
   wall. Accepted only with consistent direction across all 3 reps.
3. **Record-only**: forget volume, negative-dentry share (ENOENT lookups
   are dentry-cached too — the collapse measures them implicitly), the
   readdir/readdirplus mix shift (gate17's kernel-pick variance), any
   rc_validation anomaly, per-rep count variance (guest caching decisions
   are timing-dependent at the TTL boundary; counts follow the gate16 rule
   — ≥, never ==).

### 2. Decision rule (pre-registered)

- **Ship candidate**: t300 pytest-step op count ≥ **−25%** vs t1 (the
  cacheable classes are ~37% of ops; the bar demands ~⅔ of them collapse)
  AND step-wall median ≥ **−15%** AND zero new rc_validation anomalies.
- **The knee**: if t300 ships but t30 captures ≥80% of the count win, t30
  is the ship candidate (smaller staleness window under the coherence
  rider below). If only t30 clears the bar and t300 does not, suspect
  boundary variance — re-run before believing it.
- **Miss** (count −<25% at t300): the floor is first-touch + non-cacheable
  classes; the §4k block-hybrid fork stands with a strengthened case, and
  the page-cache-absorption argument is measured rather than asserted.
- Any default change is a follow-up phase with its own gate
  (rollback-under-TTL dig + the gate14 stash/pop replay at the candidate
  TTL). This phase produces the measurement only.

### 3. Coherence analysis (why the dig itself is safe; the rider for later)

- **In-window (linear shape)**: between checkpoints the tree mutates ONLY
  through the guest's own ops; a FUSE client self-invalidates the
  dentries/attrs it mutates. Long TTLs are safe by construction.
- **Restore (linear)**: the restored generation IS the checkpointed
  generation, and the guest caches are captured in the RAM image — they
  describe the same tree. Safe.
- **Rollback/branch (the hazard)**: `swap_tree` bumps every live node's
  generation + the tree epoch, so stale NODEIDS revalidate — but unexpired
  guest dentry/attr caches are NOT revoked (no FUSE notify over this
  transport). A guest holding a 300 s dentry across a rollback onto a tree
  that changed that path reads stale content for the TTL's remainder.
  **This hazard class exists today at 1.0 s** (window 1 s); TTL raises
  scale the window, not the class. Rider: TTL stays a per-boot/per-shape
  config; rollback-exercising shapes keep ≤1.0 s unless a post-restore
  guest cache drop lands (scoped followup, not this phase).
- **Guest clock lag (§4d)**: the TTL countdown runs on the guest clock;
  post-restore lag stretches cached entries in host time. Bounded by the
  lag (seconds); noted, not a blocker for the dig.

### 4. The dig script

`benchmarks/agent-state/ttl-ab.sh` — combo-ab.sh's loop shape, three arms,
into `out/p18-ttl-ab`. Usage: `OUT=<dir> bash benchmarks/agent-state/ttl-ab.sh`.
Host otherwise idle; no leftover firecracker/nydusd.

## Correctness invariants

- The dig changes NO daemon behavior at TTL=1 (control = the §4k on-arm
  config; the t1 cells double as a same-session consistency check against
  p17-combo-ab/on-*, whose counts were 153.2–154.1k).
- No default changes, no contract edits — hence no owner sign-off gate for
  the dig itself (the 17-F1 precedent: config-only decision cells measure
  first; contract questions return with data).
- rc_validation must stay clean on every cell (the harness's unexpected-rc
  oracle); any ESTALE storm or revalidation anomaly kills the ship case
  regardless of counts.

## Non-goals

- No FUSE notify (notify_inval_entry/attr) implementation — the proper
  rollback-hazard fix, scoped only if the ship decision returns.
- No WRITEBACK_CACHE re-examination (Phase 17 evidence-parked it: 3320
  ops / 6 ms / 1.4 MB written per step — nothing to aggregate).
- No read-side page-cache elision — that is block-hybrid's frame; this
  dig's miss branch is what sizes it.
- No per-shape TTL policy machinery in the adapter (follows the ship
  decision, if any).

## Records plan

- baselines-config.md **§4l**: arms, count/wall tables, the decision-rule
  verdict, and the fork it feeds (default-change gate vs block-hybrid).
- explore.md: SCOPED → LANDED lines; roadmap line for phase 18.
- §5 reproduce: ttl-ab.sh line.
- This spec gains an Outcome section.

## Open questions

- How much of the 38k lookup class is negative (ENOENT) dentries? The
  census doesn't split them; the count collapse measures them either way.
- Does the guest's readdir/readdirplus pick (gate17's 121↔127 variance)
  shift systematically under long TTLs (readdirplus pre-populates dentries
  AND attrs — under a 300 s TTL one readdirplus could suppress a whole
  dir's later lookups/getattrs)? Record-only observation.
- Does attr caching interact with the gate14 mtime-skew rule (guest-owned
  mtimes must not surface as phantom modifications on revalidation)? The
  linear dig doesn't stash/pop; the rollback gate would exercise it.

## Outcome (landed 2026-08-15; baselines-config.md §4l)

**Verdict per the pre-registered rule: decisive MISS — the lever is
perf-refuted; nothing ships, no gate needed, the default stays 1.0 s.**

Dig: `ttl-ab.sh`, `out/p18-ttl-ab`, 9/9 cells, rc_validation clean
throughout. Pytest-step medians (3 reps per arm):

| arm  | fs_ops | lookup | getattr | flush | read MB | step wall |
|------|--------|--------|---------|-------|---------|-----------|
| t1   | 153.6k | 38.1k  | 19.2k   | 21.1k | ~348    | 16.9 s    |
| t30  | 152.7k | 34.9k  | 20.2k   | 21.0k | ~359    | 16.5 s    |
| t300 | 151.2k | 34.7k  | 20.1k   | 21.0k | ~356    | 16.5 s    |

- Count at t300: **−1.6%** vs the −25% bar. Wall: −2.4% vs the −15% bar
  (inside §4f noise; the last round-robin ran hot on every arm).
- lookup is the only class that moves (−9%): ALL re-access at intervals
  >1 s — negative dentries included — is ≤3.4k ops/step. getattr ticks UP
  +5% (the readdir/readdirplus kernel-pick shift — open question 2,
  observed). flush, read volume: flat.
- Consistency: the t1 cells (153.4–154.8k ops) reproduce the §4k on-arm
  band (153.2–154.1k) from two hours prior on the same host.

**Reading: the 153k ops/step are first-touch-dominated at every TTL; the
guest caches have almost no re-access to absorb.** Open question 1
(negative-dentry share) is answered by bound: ≤3.4k ops/step of re-access
exists at all, so negatives can't be a large hidden share of the 38k.

Fork resolution per §4k: the TTL lever is refuted. Block-hybrid is the
remaining structural lever, with its premise now measured — the in-guest
page cache also only absorbs re-access, so its win must come from removing
the per-op FUSE round trip on FIRST-TOUCH traffic (metadata locality +
batched block fetches), which the ~7 s/step ceiling measured on this same
workload already bakes in.
