# Phase 60 design: the tail-storm endgame — async triple-leg materialization, builder writeback pacing, build debounce

- Date: 2026-08-22
- Status: leg p60a implemented + MEASURED OUT 2026-08-22 (the prediction
  falsified on its own runs: pacing cut build-window Dirty −33% but left
  io.some unchanged and stretched build walls +46% (9.1→13.3 s), RAISING
  deep-exposure legs 0/9→4/9; the exposure law held 4/4 under pacing —
  baselines-config §4an); leg p60b implemented + MEASURED OUT 2026-08-22
  (the coalescing works — storms −31%/run, 15 kicks skipped over 3 runs —
  but the sizing premise is false: the live ck→rb gap is 3.76–6.32 s, not
  ~2 s, so the hold expires pre-rollback and the ck's own build still spans
  it; a ≥6.5 s window pushes storms into the next burst and prices a
  mid-hold fork at a full 6.3–10.1 s sync build — §4ao); **resolved
  2026-08-22 by p61 (`lazy_build`, opt-in) instead of p60c**: suppressing
  the speculative builder kick removed the storm at the source — the armed
  gate v3 (live + capture_dir + lazy) PASSED c46 in both runs (med 455/534
  vs 900, max 652/629 vs 1100; §4ap, gate24 STAMPED #7); the consumer
  sweep is GREEN 2026-08-22 (§4aq: gate25 + p27 armed PASS, zero `built`
  lines, the sync mint intact) — the flip's only remaining leg is owner
  approval; p60c (the
  durability-contract change) is shelved unless eager fork-readiness must
  coexist with live capture on the block arm. **The flip LANDED
  2026-08-23 as p62** (owner-approved option A: the triple is the
  block-arm DEFAULT, adapter-side, + the p62 capacity guard; zero-env
  certification PASS ×2 — c46 med 453/387, max 468/492, net 914/939 s,
  the fastest ever through gate24; §4ar, gate24 STAMPED #8)
- Inputs: baselines-config §4ak (p58), §4al (p59 mechanism + capture_dir),
  §4am (p59-v2 double failure); gate24 header STAMPED #4–#6; p59c/p59d
  injected-backlog reports (`/mnt/disk/agentstate/p59c-dig-report.md`,
  `p59d-dig-report.md`); v2 evidence
  (`/mnt/disk/agentstate/gate24-p59-liveon-v2-{1,2}`)
- Closes: the last storm-exposed rollback-tail leg (the on-device land
  copy-back residual, 85–94% of every inflated knob-ON tail)
- Feeds: the block-arm live-flip re-evaluation (the p58 protocol's flip
  criteria, still owner-gated)

## Sequencing rule (house rule from the c46 saga, unchanged)

One capture variable per gate run. The legs are strictly ordered, each
holding every other variable fixed; no leg lands while another leg's
validation is in flight:

1. **p60a — builder writeback pacing** (no contract change, knob-gated,
   default off). Validation: the p59c injected-backlog harness (the tight
   red loop) + dedicated digs; gate24 untouched.
2. **p60b — build debounce** (frequency reduction, knob-gated, default 0 =
   off). Validation: same harness; measured side effect = fork-readiness
   lag (reported, owner-priced).
3. **p60c — async copy-back with a consumption gate** (state-triple
   durability contract change; spec'd here; implements only if p60a+p60b
   do not get the armed gate green). Validation: unit (the p57 never-strand
   test shapes extended) + injected harness + crash drills.
4. **The armed gate** (gate24 live-ON + capture_dir + whatever legs landed)
   ×2 under a certified window; budgets stay 900/1100, never a numeric bump.

## Problem

With `AGENTVFS_FC_CAPTURE_DIR` armed, the rollback tail's copy and parse legs
are off-device and flat (17–32 ms / 103–172 ms on all 6 v2 legs). The tail's
remaining on-device leg is the LAND phase: `finish_checkpoint`'s copy-back
of `uppers/upper-<hex>.img` from the tmpfs capture dir (sparse copy +
`sync_all` + `fsync_dir`) plus store serialize/`write_ref`/finish — measured
residual 675–2651 ms = 85–94% of every inflated v2 tail, 593–1897 ms in the
p59d injection. It is synchronous inside the verb because the state-triple
contract says LANDED ⇒ the upper leg is on-device, durable, and named
(consumed by rollback/fork rebind, `adapters_fc.py:555` `cp --sparse`).

The storm it rides is the per-commit async image builder: 2.6–3.2 GiB
staging materialize + `mke2fs -d` per build, walls 4.8–19.4 s idle,
12.5–21.9 s in-gate (27.8 s under injection), duty ~30% of gate wall and
~100% during verb bursts; every commit kicks (checkpoints AND rollbacks —
each rollback sows the next verb's storm); the latest-wins slot drops kicks
that arrive mid-build (5 drops in the liveon run, 0 in control — cadence,
not policy). The separating law (p59c, held 6/6 across the v2 runs):
build-window overlap ≥1.2 s OR residual storm io.some ≥50 ⇒ inflated;
exposure ≤0.5 s ⇒ flat. When the queue is drained, knob-ON tails fit the
frozen budgets (v2 run-1 rb c3: 874 ms in-budget with ~7 ms overlap).

Posture is settled law, not the issue: p59c refuted per-event posture
sensitivity (both postures inflate into the same 1.1–2.9 s class under a
held backlog); posture only shifts exposure probability. Nothing in this
spec reopens that.

## Leg p60a — builder writeback pacing (no contract change)

The builder is the dominant dirty-page generator in-gate; the tail's fsync
joins stall behind its GiB-scale standing Dirty. Pace the staging
materialize so writeback never stands deep:

- After each staged file (or every N MiB of staged content), issue
  `sync_file_range` (front-load writeback without blocking on it) — the
  builder's dirty pages enter writeback immediately instead of accumulating
  to the throttle ceiling. Do NOT `fadvise(DONTNEED)` the staging pages
  before `mke2fs -d` reads them (evict-then-reread would ADD device reads);
  DONTNEED is correct AFTER mke2fs for the staging tree, and after the
  rename for anything still cached.
- Fallback/intensity knob: an optional rate pacer (sleep between chunks to
  hold a target MiB/s) behind the same knob value, only if sync_file_range
  alone leaves the standing Dirty high in the injected harness.
- Prediction (falsifiable on the p59c harness): knob-ON injected digs hold
  Dirty+Writeback far below the 2–4 GiB band during builds, io.some stays
  under the ≥50 arm, and the exposure law's first arm stops triggering
  (tails flat even when a rollback overlaps a build window).
- Cost accounting: builds may run slightly longer in wall (writeback is
  front-loaded, not avoided) — report per-build wall deltas; a build that
  takes 20% longer but never stalls a 300 ms verb into 3 s is the win.
- Knob: `AGENTVFS_FC_BUILD_PACER` (adapter env → daemon block config
  `build_pacer`), default off = today's exact behavior.

## Leg p60b — build debounce (frequency reduction)

Builds are speculative materializations (the correctness floor is
`ensure_image`'s on-demand build; a build's output is consumed only by a
fork/restore that names the root). Today a kick lands on every commit and
the worker starts it immediately; under a verb burst the worker runs at
~100% duty building roots that the next commit's kick supersedes (the
latest-wins slot then drops the pending one — the work between kick and
drop is pure storm).

- Debounce: when a kick arrives, hold the slot for a quiesce window
  (`AGENTVFS_FC_BUILD_DEBOUNCE_MS`, default 0 = off = today's behavior);
  a kick that lands during the window replaces the held root. Only the
  last root of a burst starts building, ~the window after the burst ends.
- Side effect to price honestly: fork-readiness lag grows by the window
  (a fork arriving inside the window pays ensure_image's synchronous
  build — the pre-builder status quo ante). The fork path's latency A/B
  rides the validation (the p29 warm-fork spike shape).
- Prediction: fewer, later storms; gate-level builder duty drops from
  ~30% toward the burst-free floor; the exposure probability (the thing
  posture actually controls) drops for ALL verbs.

## Leg p60c — async copy-back with a consumption gate (CONTRACT CHANGE)

Only if p60a+p60b don't green the armed gate. LANDED currently means the
upper leg is on-device + durable + named. Change: LANDED reports when the
CAS apply + `write_ref` are durable (the fs-state watermark — unchanged);
the upper leg materializes POST-verb on the builder's serialized worker
(a second latest-wins slot, same worker — never a second writer on the
queue).

- Pending registry: `BlockShared` keeps `upper_pending: Map<root, tmpfs
  path>`; verbs-detail gains `upper_copyback_ms` + a pending gauge.
- Consumption gate: every consumer of `uppers/upper-<hex>.img` — the
  rollback/fork rebind (`adapters_fc.py:555`), `restore_path` into an
  offline upper, `gc_images` (a pending upper is KEPT by construction),
  `ensure_image` — consults the registry first: pending ⇒ block (bounded,
  loud on timeout) until materialized. The realistic race is narrow by
  construction: the rollback tail lands the PRE-rollback root while the
  rollback targets an older root; a rollback immediately re-entering the
  just-landed root is the only same-instant consumer.
- Crash window, stated honestly: between LANDED and copy-back-complete the
  upper leg lives only on tmpfs — it survives a daemon crash (the restart
  sweep already handles `.copy-*` orphans; a pending upper at restart is
  re-materialized or loudly discarded per the p57 hazard-4 pattern), it
  dies on host reboot — along with the paused VM, but NOT along with the
  checkpoint: the checkpoint's CAS state is durable and the upper leg is
  re-derivable from it in principle (the p28 inverse-harvest machinery,
  `restore_path_into_upper`, writes CAS content into an offline upper via
  debugfs). The spec'd failure posture: consumption of a lost upper leg
  fails LOUDLY with the rebuild pointer; never a silent gap.
- Precedent to ride: p57's never-strand machinery (`last_landed_seq` /
  `last_landed_root`, the land-failure probe classification) is the exact
  shape for the pending registry's failure paths.
- Expected effect: the tail's on-device part shrinks to the CAS apply +
  ref write — measured 30–75 ms even inside the failing p58 cell.

## Rejected alternatives (recorded, not scheduled)

- **Cgroup io.weight/io.max on the builder** — the correct mechanism
  class, blocked on owner sudo (no passwordless sudo, no user manager;
  `scripts/gate-isolate.sh` prints the owner-blessed shape). Remains the
  owner-sudo chase path, not a default mechanism.
- **Numeric budget bumps** — forbidden by the stamped rule (STAMPED #2/#3:
  "never another numeric bump").
- **In-pause forced drain on the live path** (syncfs at checkpoint end) —
  re-couples the pause to writeback depth and erases live's checkpoint win
  (the very thing under evaluation). The p52 syncfs-rewarm knob already
  measured the weak form out.
- **O_DIRECT staging writes** — bypasses the Dirty mechanism entirely but
  pays alignment/complexity on 37–39k small files; sync_file_range pacing
  is the same goal at fsync-semantics safety. Revisit only if p60a fails.

## Validation plan (per leg, in order)

1. p60a: `cargo test -p agentvfs` green (add a pacing smoke: knob set ⇒
   builds complete, root byte-identical); then the p59c injected harness
   knob-OFF vs knob-ON (3 digs each, stock posture fixed): PASS = knob-ON
   tails flat (<570 ms) in ≥5/6 runs AND Dirty band visibly lower during
   builds; report per-build wall deltas.
2. p60b: same harness + a fork-latency A/B (the p29 spike shape); PASS =
   storm count per dig drops measurably, tails flat, fork latency delta
   recorded and bounded by the debounce window.
3. p60c (only if needed): unit first (pending-registry crash drills riding
   the p57 test shapes), then the harness, then a dedicated live dig with
   an immediate same-root rollback probe (the consumption-gate race cell).
4. The armed gate ×2 (live-ON + capture_dir + landed legs), certified
   window, 1 Hz sampler per run (the p59 sampler pattern folds into the
   gate driver as part of this arc — the 15 s watch cadence never resolves
   a rollback window). PASS = c46 budgets (900/1100) green in both runs.
   Only then: the p58 flip evaluation (tripwire arithmetic, net-wall
   accounting, consumer sweep incl. gate25/p27, owner approval).

## References

- `benchmarks/agent-state/baselines-config.md` §4ak/§4al/§4am
- `scripts/gate24-block-hybrid.sh` header, STAMPED #4–#6
- `/mnt/disk/agentstate/p59c-dig-report.md`, `p59d-dig-report.md`
- `/mnt/disk/agentstate/gate24-p59-liveon-v2-{1,2}/`
- p57 never-strand precedent: §4aj; p28 inverse harvest: §4r
- Builder code: `src/agentvfs/src/image_builder.rs` — functions
  `BlockShared::capture_upper` (sparse copy staging), `land_harvest_cap`
  (`.harvest-work`), `finish_checkpoint` (rename / EXDEV copy-back),
  `build_image` + the builder kick/worker loop, `sparse_copy` (line
  numbers drifted at 38b0a2d — grep the function names)
