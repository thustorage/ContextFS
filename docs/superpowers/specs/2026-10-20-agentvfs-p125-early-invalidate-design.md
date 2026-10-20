# p125 — early coarse invalidation at the rollback verb (design)

Date: 2026-10-20. Status: LANDED, default-OFF — the A/B washed (see §2).
`AGENTVFS_NOTIFY_EARLY=1` opts in.

Parent records: explore.md §6.10 p124 (the coarse INVALIDATE_ALL rewrite;
the ~330 ms reset-shape rollback envelope = drain + swap + the guest's
synchronous `shrink_dcache_sb`, with the 250 ms apply-ack head start
outlived as the expected steady state), p122 (the drained in-place
rollback timeline: drain stop 5–8 ms + sync ~0 + verb interior
~60–80 ms), §13 (the verb-latency frontier is the rollback envelope).

## 0. What this changes, and why that is legitimate

Today the coarse invalidation batch is built under the control lock at the
END of `rollback_with_delta` and pushed after the swap lands. The guest's
apply (an eager dcache shrink on the notify2 kernels) starts only then, so
the verb's apply-ack wait pays the shrink's full ~330 ms minus the 250 ms
bound.

The shrink does not depend on the swap's output — INVALIDATE_ALL is
content-free. The only correctness requirement is ordering: no old-view
cache entry may survive PAST the swap's visibility point, and the
post-swap push + apply-ack already guarantees exactly that. Pushing an
ADDITIONAL identical batch at verb entry is therefore semantics-neutral:

- Drained fs-arm flow (the default): the guest's userspace is SIGSTOPped
  before the verb arrives (the daemon's first knowledge of the rollback IS
  the apisock POST), so the early shrink runs on a quiesced guest and
  overlaps the verb interior (force-land + swap + delta + pack).
- Undrained flow (a caller-driven rollback on a live guest): the guest
  may re-populate caches from the pre-swap tree between the two pushes.
  The post-swap push re-invalidates — idempotent, exactly the class the
  TTL backstop and the post-swap ack already cover. The early push merely
  doubles the shrink count for that flow.
- Empty-delta rollback: the post-swap side pushes nothing today (no view
  change). The early push cannot know the delta in advance, so it fires
  anyway — one wasted dcache shrink on a drained guest. Recorded price;
  rare and harmless.

Non-goals: moving the push EARLIER than the verb (a harness-side
RBDRAIN_START marker + pre-verb notify would win the drain window too,
~10–60 ms; priced and deliberately skipped here — the in-handler push
captures the verb interior with zero harness coupling), the branch_select
verb (its daemon-side interior is trivial; nothing to overlap), and any
guest change (p126 owns that).

## 1. Mechanism

`rollback_with_delta` (src/agentvfs/src/vfs.rs), at the head, BEFORE
`control_lock()`:

```rust
// p125: early coarse invalidation — see spec. Content-free, advisory,
// idempotent; the post-swap push + apply-ack owns the correctness edge.
if self.notify_on && self.notify_early_on {
    self.notify_push(crate::notify::NotifyBatch::invalidate_all());
}
```

- Locking: trivially satisfies the "push never under the control lock"
  rule (no locks held at verb head).
- Knob: `AGENTVFS_NOTIFY_EARLY` (env), default OFF since the A/B washed
  (§2), `=1` opts in. Read once at mount like the other notify knobs.
  Dark channel: the push counts-and-drops as ever.
- The post-swap INVALIDATE_ALL + `notify_wait_applied(250 ms)` is
  UNCHANGED. `wait_applied`'s delivered==applied accounting covers both
  batches; the ack the verb waits on is the post-swap batch's (the
  correctness edge), and the early batch's re-post arrives earlier.
- Census: no new Stage — the existing `notify.batches`/`notify.records`
  counters honestly show 2 batches per rollback when early is on.

## 2. Expected value and measurement

Pre-registered A/B (scripts/spike/p125-early-invalidate-ab.sh): pylint
reset cell, 2+2 interleaved, `AGENTVFS_NOTIFY_EARLY=0` vs `=1` on the
default kernel (vmlinuz-notify2probe, eager apply). Bar: rollback median
improves by ≥ the verb-interior estimate (≥ 40 ms) with no cell redness.

**Model correction (2026-10-20, pre-data)**: the apply-ack's
delivered==applied accounting covers ALL delivered batches, so the verb
still waits on the early batch's shrink completion — on pylint-class
dcaches (shrink ~330 ms ≫ interior ~70 ms) the expected win collapses
to ~zero (and the early batch can even extend the wait past the 250 ms
timeout cap's protection, ~+15 ms).

**VERDICT (2026-10-20, the A/B ran)**: pylint reset, 2+2 interleaved on
the eager kernel — **early 331.2 ms vs late 335.2 ms median (−4.0 ms,
noise) — the wash confirmed**. The knob's default is OFF; the lever
stays opt-in for the eager-fallback posture on small-dcache shapes
(shrink ≤ interior). p126 is the structural answer.

## 3. Tests

- vfs.rs swap battery through NotifyCapture: armed+early → exactly TWO
  INVALIDATE_ALL batches (early then post-swap, order pinned); knob-off
  → exactly ONE (the p124 contract preserved); disarmed/dark → none.
- The existing p124 pins (`p124_ack_wait_wiring`,
  `p124_sig4_swap_drops_queued_attr_batches`) keep their shape with the
  knob pinned off where they assert exact counts.
- gate9d full run (the r4 pin re-stamps for the suite delta).

Kill condition: any spike cell redness or a rollback-median regression
past noise → revert to opt-in (`=1` only) and record.
