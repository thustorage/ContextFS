# p122 — fs-arm drained in-place rollback (design)

**Date:** 2026-10-18
**Status:** spec — owner call made (the p120 §5 deferral is lifted: the
fs-arm in-place default change is funded, with the drain as the honesty
mechanism)
**Owner direction:** explore #3+#5 from the 2026-10-18 census session —
the fs-arm in-place rollback default flip AND the notify-era guest
quiesce that closes the §13 kept-open-fd resurrection residual now that
the block arm (its previous structural closure, §6.4) is retired.

## 0. Why now

Three facts landed since the fs arm got its restore default:

1. **p38** split `swap_tree` into `swap_rebuild` + policy; the targeted
   generation bump made in-place survivable (26/26 continuity digs).
2. **p118/p120** gave the fs arm a push channel (default ON): the swap
   delta rides INVAL_ENTRY/INVAL_INODE batches instead of TTL discovery.
3. **The block arm is retired** (2026-10-17), and with it the drain —
   the only honest closure of the kept-open-fd / MAP_SHARED
   resurrection class. The fs arm today carries that class witness-only
   (`delta.open_rewound`, p40) with the recorded advice "restart the
   workload or pick the block arm". The second half of that advice no
   longer exists.

And the cost shape: fs-arm rollback = kill FC + daemon + serve, fresh
daemon, warm-pool claim, memsnap serve, uffd `snapshot/load` —
275–394 ms (§7.3), plus the whole respawn machinery's exposure surface
(the p41 pause/resume anomaly class lives on that path). The p30
measurement put fs-arm in-place at 31–35 ms (Gate-5 class). The drain
adds sweep+sync (p43 measured stop 1–3 ms, apply-side sync small under
no_writeback) — target envelope ≤100 ms, ≥3× below restore, with the
resurrection class closed by construction instead of witnessed.

## 1. Semantics contract (the flip's product statement)

Rollback on the fs arm becomes: **the filesystem rewinds to the
checkpoint's tree in place; memory and processes keep running.** The
checkpoint's RAM half is untouched and remains available to fork and to
an explicit restore-mode rollback (`AGENTVFS_FC_ROLLBACK=restore`, the
opt-out, keeps today's kill+respawn+uffd path).

Visibility rules (unchanged from Gate 5 / p38, restated for the drain):

- New opens see the rewound tree immediately (swap + targeted bump +
  p118 push; TTL discovery stays the backstop).
- Kept-open fds on nodes that left the tree drain onto zombies: old
  content stays readable, post-rollback writes orphan onto the dead
  inode — discarded by construction, named by the `open_rewound`
  witness. Same semantics as the block drain's replacement-apply
  orphaning (p42), achieved here by the inode table's zombie drain
  instead of guest-side rename.
- Rewound files (path survives, content rewound): invalidated (targeted
  bump + INVAL_INODE); clean pages refetch rewound content; live DAX
  mappings show the re-materialized scratch through the window
  (vfs.rs:4595–4601, MAP_SHARED visibility is immediate).
- Running binaries that mapped rewound content: re-exec/remap advice
  stands (Gate 5's recorded narrowing).

**What the drain closes:** the resurrection vector — guest-dirty or
guest-staged bytes surviving the swap point and landing in the NEW tree
afterwards (p40's class). The drain does NOT change orphan semantics of
kept-open handles (that is semantics, not corruption).

## 2. Mechanism (the sequence)

```
driver (guest, wait_go on rollback, fs-drained armed):
    _drain_arm           # p42 two-pass SIGSTOP sweep + all-T wait (replay_driver.py:343-426)
    os.sync()            # flush staged writes + MAP_SHARED dirty pages into the OLD tree
    print RBDRAIN_SWEPT  # the ack marker (extended, see §3)
    block on the real GO # guest is now quiesced: no syscalls, no DMA
host (adapter):
    poll guest.log for the swept ack  (new _wait_rb_swept, modeled on _wait_rb_applied:2963)
    POST /api/v2/agentvfs/rollback {root, include_delta: true}
        # force_land_locked → swap_rebuild (targeted bump, shrink window,
        # dax_rollback_scratches, orphan sweep) → witness → notify push
    write GO
driver:
    finally: _drain_cleanup  # CONT all + cancel watchdog (:428-451)
```

Ordering invariant the drain buys: **every guest-dirty byte lands in
the old tree before the swap; after the swap there is nothing left to
resurrect.** sync's role on the fs arm is narrower than on the block
arm: regular writes are already writethrough (no_writeback — no dirty
page-cache mass accumulates), so the guest-side dirty mass is
MAP_SHARED pages, which sync flushes via the iomap writepages path as
ordinary WRITEs into the old tree. Daemon-side staged content has
already arrived host-side at that point; its lineage rules across the
swap are the p39 machinery's business, unchanged by the drain. The
swap then discards the old tree atomically (one `write_ref`, the p5
crash contract).

Ordering invariant the drain buys for DAX: guest CPUs are stopped
during `dax_rollback_scratches`' in-place pwrite re-materialization —
no DMA can interleave with the rewrite of a live_write scratch. (The
current opt-in in-place path runs this barrier daemon-side only; the
DMA-during-rematerialize race is real there and the drain closes it.
Recorded, not yet reproduced — the spike battery asserts it, §4.)

**The FC pause leaves the fs-arm rollback path.** Today's opt-in
in-place pauses the VM around the verb (adapters_fc.py:2830/:2896).
Under the drain, guest userspace is already stopped and virtiofs/DAX
have no kernel-initiated writers, so the pause buys nothing and costs
the p41 anomaly exposure. `snapshot/create` keeps its pause elsewhere
(out of scope).

**No guest kernel change.** The drain is guest-userspace (the p42
machinery is fs-agnostic: sweep, all-T wait, watchdog, CONT — only its
arming condition and the FIFREEZE target are block-bound). The notify
channel stays an acceleration, never the dependency (p118's standing
note): an unarmed guest gets the same drain with TTL-paced discovery.

## 3. The wiring deltas

- **Driver** (`replay_driver.py`): arm drain for rollback when the new
  fs leg is set (the adapter writes `asfsdrain=1` in the boot args —
  see §3's knob row); skip `_freeze_upper`/`_thaw_upper` (fs arm has no
  upper — freeze's role was jbd2 checkpoint + tripwire, both
  block-shaped); ack = a NEW marker `RBDRAIN_SYNCED seq=<verb-seq>
  n=<stopped> stop_ms=<t> sync_ms=<t>` printed from wait_go. The seq
  tag is load-bearing: the drain arms inside wait_go, so the ack prints
  BEFORE the verb's ATVERB — a count-based host wait races (the ack is
  already in guest.log when the host sees the ATVERB; bring-up caught
  exactly this), the seq tag never does.
- **Adapter** (`adapters_fc.py`): fs-arm `_rollback` routes to a
  drained-in-place flow by default: `_wait_rb_swept` (timeout bounded
  by the 30 s watchdog) → verb → GO; `_rollback_inplace_enabled` flips
  its fs default; `restore` keeps the envelope path verbatim. The verb
  keeps `include_delta: true` (the witness stays computed and logged).
- **Daemon**: one new census gauge — `swap.stale_view_reconstructed`
  (stage counter): the p39 stale-view flush reconstruction fired
  post-swap means guest-dirty bytes crossed the swap point. Under a
  completed drain it stays at 0; nonzero means the drain leaked (the
  spike battery greps the census snaps). No change to `swap_rebuild`,
  the witness, or the notify push. (As implemented, the gauge counts
  only the prefix-match reconstruction — the ticker-append collapse is
  a legit continuation shape, not a leak; the guest-side content
  assertions remain the primary evidence.)
- **Knob registry**: `AGENTVFS_FC_ROLLBACK` fs default `inplace`;
  `AGENTVFS_FC_RBDRAIN` extends to the fs arm (`asrbdrain=0` still
  opts out — and the opt-out now means witness-only, the pre-p122
  honesty level, recorded in the verb response).

## 4. Kill conditions / evidence bars

House order — unit, spike, census/perf, gates; any red stops the flip
(the p79/p80/p92 discipline), opt-out stays one env away.

1. **Unit**: swap under synthetic staged writes + fake dirty mapping;
   the post-swap-staged-flush gauge; witness contents under kept-open
   handles. Suite re-pin (r4) stamped in the landing commit.
2. **Resurrection spike (new)**: a guest prober with three arms —
   (a) mmap-writer dirtying MAP_SHARED up to the GO, (b) a kept-open
   streaming write fd, (c) a writable-DAX mapping dirtying a marked
   file. Drained rollback mid-stream; assert post-rollback content ==
   the checkpoint's bytes on all three, and the witness names (b).
   **Negative control**: the same spike with `asrbdrain=0` reproduces
   the resurrection on (a) and (c) (the p42 PASS-DEMO pattern — the
   closure-honesty A/B).
3. **Continuity**: `p32-fs-inplace-continuity.sh` and
   `p40-stale-write-hole.sh` (P40_EXPECT=fixed) on the drained path on
   the default kernel (vmlinuz-notify2probe) — tickers survive, deleted
   mmap fallback SIGBUS stays the recorded semantics, teardown clean.
4. **Perf**: rollback median on the gate14 calibration cell ≤100 ms
   (target, not a freeze — the freeze comes with the gate14 re-run);
   step wall on reset shapes not regressed past the noise band (the
   drain adds sweep+sync to every rollback verb); perop
   store_bytes_delta/rss_bytes_delta on rollback rows DROP (no serve
   spawn, no fresh daemon RSS — recorded, not barred).
5. **Gates**: gate9d 43/43; gate14 fs column 48/48; rollback budget
   row (matrix.json:87, currently 1600) re-frozen only after the
   landed-shape numbers exist.

## 5. Explicitly out

- QEMU arm (regression-only), block arm (retired).
- Checkpoint semantics: RAM is still captured at checkpoint; only
  rollback's use of it changes. RAM-free checkpoints (p32) untouched.
- Auto-checkpoint-on-rollback (preserving the pre-rollback delta as a
  branch) — a product question, deliberately not bundled.
- Making the notify push load-bearing: an unarmed guest gets the
  identical drain with TTL-paced discovery (slower envelope, same
  honesty).
- The DAX-window capacity lever (p121's census finding) — separate
  phase, separate bar.

## 6. Failure modes (each with its loud exit)

- Guest wedges between sweep and GO: the 30 s dead-man watchdog
  CONTs all guest-side; the host's `_wait_rb_swept` timeout fails the
  verb loudly BEFORE any swap (no swap happened — safe).
- Verb fails after a completed sweep: the adapter writes GO with the
  rollback aborted; the driver's wait_go finally CONTs (existing
  `_drain_cleanup`, idempotent).
- A D-state task outlasts the 30 s sweep budget: the sweep names it,
  the rollback aborts, CONT-all — the p42 behavior, transport-free.
- Mid-swap daemon crash: the swap is one `write_ref`; recovery replays
  to old or new, never a third state (p5 contract).
- `open_rewound` non-empty under a completed drain: expected (stopped
  processes hold handles) — it stays the witness; what the drain
  upgrades is the corruption gate: `swap.stale_view_reconstructed == 0`
  (§3) asserted by the battery, not the handle count.

## 7. Record pointers

p30 (fs in-place 31–35 ms), p38 (swap_rebuild/policy split + orphan
sweep), p39 (shrink window), p40 (the witness), p42–p44 (the block
drain — machinery being ported, not reinvented), p118/p120 (notify
channel, default-on), §13 (the residual this closes), the 2026-10-18
census session (p121 attribution: why the fs arm's verb latency matters
more than its serve path now).
