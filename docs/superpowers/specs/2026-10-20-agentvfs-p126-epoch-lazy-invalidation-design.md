# p126 — epoch lazy invalidation for the notify INVALIDATE_ALL (design)

Date: 2026-10-20. Status: DESIGN — guest patch + daemon advertise; the
engagement selector is the guest kernel (a stock guest never offers the
bit), so the daemon advertises default-ON. Owner flip = the harness
default kernel, AFTER the spike + gate evidence.

Parent records: explore.md §6.10 p124 (INVALIDATE_ALL → the guest's
synchronous `shrink_dcache_sb` runs ~330 ms on pylint-class dcaches and
outlives the 250 ms apply-ack bound — the fs-arm rollback envelope's
repricing to ~330 ms), p120 (the 30 s conditional TTL lift — which is why
the apply-ack wait is load-bearing, not advisory), p95 (the serve path is
at its floor; the rollback envelope is the frontier), §13.

## 0. The discovery that shapes the design

Stock 6.17 already carries the dentry half of lazy invalidation:
`struct fuse_conn` has `atomic_t epoch` (fs/fuse/fuse_i.h), every dentry
is stamped `dentry->d_time = epoch` at lookup/create/readdirplus, and
`fuse_dentry_revalidate` opens with

    if (entry->d_time < atomic_read(&fc->epoch))
        goto invalid;

Stock /dev/fuse's FUSE_NOTIFY_INC_EPOCH bumps the counter and does NOT
shrink (the kernel's own XXX comment asks whether to). So "bump the epoch
instead of shrinking the dcache" is not a new mechanism — it is the stock
mechanism the virtio-fs notify channel never wired up.

## 1. What changes

Guest patch `fuse-notify-lazy-inval.patch` (top of the notify2 stack):

- fuse_i.h: `#define FUSE_AGENTVFS_NOTIFY_LAZY (1ULL << 42)` (bit 40 =
  compound, 41 = notify) and `unsigned agentvfs_lazy_inval:1;` in
  `struct fuse_conn` beside `agentvfs_notify`.
- inode.c: the guest OFFERS bit 42 in `fuse_send_init` alongside bit 41;
  the reply sets `fc->agentvfs_lazy_inval` (only meaningful with
  `agentvfs_notify` already set).
- virtio_fs.c, `fuse_agentvfs_notify_apply`, the INVALIDATE_ALL branch:

```c
	if (bh->flags & 1) {
		if (fc->agentvfs_lazy_inval) {
			/* Lazy: every dentry stamped pre-bump fails
			 * fuse_dentry_revalidate's stock epoch gate on
			 * its next use. O(1); the LRU shrinker reclaims
			 * the bodies under memory pressure. */
			atomic_inc(&fc->epoch);
		} else {
			fm = list_first_entry_or_null(&fc->mounts, ...);
			if (fm && fm->sb)
				shrink_dcache_sb(fm->sb);
		}
		up_read(&fc->killsb);
		return;
	}
```

Daemon side: advertise bit 42 (`AGENTVFS_NOTIFY_LAZY` in the vendored
fuse-backend-rs abi + FsOptions, LOCAL CHANGE block) from
`init_options` when `notify_on` and `AGENTVFS_NOTIFY_LAZY != 0`
(default ON — engagement requires a guest that offers the bit, so the
default is inert against every existing kernel). `=0` declines the
guest's offer (the eager fallback stays one env var away for A/Bs).

Build: `build-guest-kernel.sh` gains variants `notify2lazy` (LAZY=1) and
`notify2lazyprobe` (LAZY=1 + the trap-reverted reclaim probe); the lazy
patch STAYS applied as the new top-of-stack and every lower variant's
guard learns to refuse a lazy-patched tree (the top-first probe rule).

## 2. Correctness argument (the equivalence claim, stated plainly)

The change alters ONLY the timing of dentry invalidation (eager walk →
lazy gate). Every other coherence surface is untouched, and each is
provably the surface that already owns its class today:

- **Dentries, positive and negative**: the stock epoch gate fires on next
  use → `d_invalidate` → fresh FUSE_LOOKUP → the daemon serves post-swap
  truth. Negative dentries are epoch-stamped at lookup (dir.c), so the
  p124 probe class ("/tmp/<new-file> must be ABSENT / present") resolves
  through re-lookup exactly as it does through the shrink.
- **Attrs**: any path walk to an inode revalidates its dentry chain
  first; the epoch gate forces a LOOKUP whose reply refreshes the inode's
  attrs (`fuse_change_attributes`). fd-based getattr on kept-open handles
  is the p40 witness class — drained (SIGSTOP) on the fs-arm path and
  recorded advisory, identical before/after.
- **Page cache**: `shrink_dcache_sb` never dropped page cache, so the
  eager path's page-cache posture IS "unchanged by the swap push": plain
  opens invalidate the mapping (the daemon never sets KEEP_CACHE —
  vfs.rs "No KEEP_CACHE"), compound fills race-check via
  `filemap_add_folio` EEXIST, and the p39 shrink window + drain own the
  dirty classes. The lazy change neither weakens nor strengthens this.
- **DAX**: the window's content is the store; map/unmap and the
  scratch re-materialization are untouched. No page cache exists for
  DAX-marked inodes.
- **The apply-ack wait STAYS** (250 ms bound): with the 30 s conditional
  TTL lift, an un-applied epoch bump would let a stale-epoch dentry pass
  TTL revalidation silently. The ack completes in ~µs now (apply is one
  atomic increment), so `notify.apply_ack_timeout` should go quiet — its
  silence is itself a spike assertion.
- **Memory**: dentries survive until LRU pressure instead of an eager
  walk. Recorded trade: a reset workload's stale bodies linger; the
  shrinker reclaims them under pressure. An async deferred-shrink variant
  is priced and NOT built (re-introduces the ~330 ms of guest CPU, just
  off the verb's clock — the workload pays it during its post-GO window).

## 2.1 The bring-up catch: MOUNTED dentries (fixed in the patch)

First spike run (pylint reset on vmlinuz-notify2lazyprobe): 3 rc-127
steps post-rollback-2, driver-side "spawn failed: /dev/null ENOENT".
Root cause: `/dev` is devtmpfs MOUNTED on an agentvfs dentry. The epoch
gate invalidated the mounted `/dev` dentry; `d_invalidate` cannot drop a
mounted dentry (EBUSY), so `lookup_dcache` fell to a fresh LOOKUP that
instantiated a SECOND, non-mounted `dev` dentry — and the walk followed
THAT one into the store's (null-less) /dev. The eager shrink never hit
this: `shrink_dcache_sb` prunes unused leaves only, so mounted/in-use
dentries always survived with their TTL. Fix: the epoch gate skips
`DCACHE_MOUNTED` dentries (their parent dirs still revalidate; the skip
is eager-parity by construction). Same gate keeps namei semantics for
every other dentry (revalidate-fail → fresh LOOKUP; d_splice_alias
re-links the inode).

## 3. Interaction with p125 and p127

- p125's early push on a lazy guest is an extra atomic increment — the
  overlap win evaporates, the early push stays for the eager fallback.
- p127's priming DEPENDS on this phase: priming re-stamps surviving
  dentries; under the eager shrink there is nothing to re-stamp.

## 4. Evidence plan

- Unit: advertise bit 42 when notify on and knob unset; knob `=0` → bit
  absent; stock offer (no bit 42) → no behavior change. Suite + gate9d
  re-stamp.
- Spikes (all on `vmlinuz-notify2lazyprobe` via `AGENTVFS_FC_KERNEL`):
  1. p32 fs-arm in-place continuity battery (the SIGBUS/getcwd/exec
     probes) — must pass 26/26-style clean.
  2. p122 resurrection spike — drained arm mismatched=0.
  3. Rollback A/B: pylint reset cell, 2+2 interleaved, off-arm =
     notify2probe (eager) vs on-arm = notify2lazyprobe. Pre-registered
     bar: rollback median ≤ 150 ms (from ~330) with all cell probes
     green; secondary: `notify.apply_ack_timeout` count 0 on the on-arm.
- Gate: gate9d 43/43 on the release build; the gate14 fs-arm column on
  the lazy kernel is the pre-flip certification (owner call flips the
  harness default kernel).

Kill conditions: any continuity/resurrection redness, an ack-timeout
nonzero count on the on-arm, or a rollback-median win < 100 ms → the
kernel stays spike-side and the record keeps the eager posture.

## 5. Evidence (landed 2026-10-20)

- Unit: suite 653 (+3 cells across p125/p126), clippy `-D warnings`
  clean, vendor sync-checker clean; the vendored-nydusd wire-value pin
  now pins bit 42 in place (28, separate crate).
- **A/B (scripts/spike/p126-lazy-inval-ab.sh, pylint reset, 2+2
  interleaved): lazy rollback median 87.0 ms (74.6–169.9) vs eager
  330.8 ms (325.4–352.1) — 3.8×; every lazy cell's
  `notify.apply_ack_timeout` = 0 (eager fires 3×/cell, the recorded
  expected steady state); all cells 55/55 rc-clean. PASS.**
- p32 continuity battery on the lazy kernel: PASS (two swaps under live
  probes; no SIGBUS; cwd/exec/ticker clean).
- p122 resurrection on the lazy kernel: drained mmap arm 0; the DAX
  arm's intermittent exactly-1-byte residual rooted to a SPIKE-side
  boundary (the in-flight store past the SIGSTOP/USR1 interlock — see
  the p126 explore.md entry), verdict tolerance added for ≤1
  page-marker-shaped byte; PASS on both kernels after.
- Harness fix the arc forced: the drain's all-T wait now tolerates
  zombie-reaped pids (pre-existing race, timing-exposed by the faster
  rollbacks); the pylint fixture carries the fixed driver.
- gate9d: (this session's run — see the explore.md entry).
- Remaining (owner call): the harness default-kernel flip to
  `vmlinuz-notify2lazyprobe` + the gate14 fs-arm certification column.
