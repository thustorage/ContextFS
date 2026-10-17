# p120 — notify phase 2: invalidate→update + the TTL lift (design)

Date: 2026-10-17. Status: DESIGN (pre-spike; nothing here is funded for a
default flip until its own gates pass). Sequenced AFTER p119 (the
fork-family shared serve) so two matrix-touching changes isolate
attribution.

Parent records: explore.md §6.10 p118 (the notify channel: spike-proven,
opt-in, carrying swap-path invalidations today), §6.7 (p74/p75: the
revalidation class — lookup+getattr ≈ 29% of ops, invalidation-driven,
not TTL-bound; p18: pure TTL extension dead at −1.6%; p77: attrcache-keep
won getattr −50% engagement and REGRESSED wall +5.8% on stale dir
mtimes), §13 (the 2026-10-17 sequencing verdicts that fund this phase).

## 0. What this changes, and why p77 is the design constraint

With the p118 push channel armed, a cached answer no longer needs TTL
expiry to be safe against out-of-band change. The phase attacks the
revalidation class at its two recorded roots, with one thesis:

**invalidate→update, not cache-longer.** p77 proved that keeping attrs
longer while letting them go stale wins the engagement metric and loses
the wall (the workload's own cache-validation reacts to stale dir
mtimes). So the phase is two coordinated halves:

1. **The TTL lift (the small half; daemon-side only).** entry/attr
   timeouts ride every FUSE reply, so raising them needs no guest patch.
   When — and only when — the INIT negotiation armed the notify channel,
   reply timeouts rise from 1.0 s to a long backstop (proposal: 30 s).
   p75 sized this slice honestly: the positive entry-TTL lever tops out
   ~5% of ops and is partially honored already; the negative side's 2.6%
   ceiling is first-probe-bound (unreachable). This half is the enabling
   condition for the second, not the win.
2. **Invalidate→update (the big half; guest patch + daemon pushes).** The
   getattr class (12.8% of ops at p75, repeats at median 2 ms through a
   WORKING 1 s TTL) is the kernel invalidating dir attrs on every child
   mutation and then revalidating in a storm. The guest patch suppresses
   the parent-dir attr invalidation on child mutations *when the channel
   is armed*; the daemon instead pushes the parent's FRESH attrs
   (ATTR_UPDATE records), so the cache is updated, not dropped.

## 1. Wire format (a delta on p118 §1)

One new record kind riding the p118 batch (same pool, same pending queue,
same 64-cap overflow → INVALIDATE_ALL escape):

    kind = 3 (ATTR_UPDATE):
    __u64 nodeid;
    struct fuse_attr attr;   /* the wire attr shape the guest cache stores */

The guest handler updates the inode's cached attrs in place (the
fuse_notify_store-shaped path), observing the attr_version rule (§3). No
dentry, no page-cache touch: ATTR_UPDATE is freshness, not invalidation.

## 2. Daemon mechanics

- **Push sites**: the WorkingTree mutators whose side effect today makes
  the guest's parent-dir attrs stale: create/unlink/mkdir/rmdir/rename/
  link/symlink/setattr(truncate)/write-commit boundaries. Each queues
  ATTR_UPDATE(parent nodeid) with the fresh attr computed from the
  WorkingTree. Swap-path batches (p118's consumer) are unchanged.
- **Coalescing**: per-parent dedup within a coalesce window (N records or
  T µs, TBD by the spike): a write storm into one dir is one update per
  window, not one per op. The hiprio queue is best-effort by design; the
  batch machinery absorbs bursts, overflow still coalesces to
  INVALIDATE_ALL (never a silent drop — p118 §3).
- **Conditional TTL**: the 1.0 s → 30 s reply-timeout change is decided
  at INIT (the daemon knows whether the guest negotiated the bit) — never
  from config. A stock guest keeps 1.0 s exactly. The TTL's role inverts:
  the push carries freshness; the TTL is the never-infinity floor that
  bounds a broken channel to today's behavior.

## 3. Guest patch (vmlinuz-notify2 = the notify stack + this)

- fuse-notify-queue.patch gains the ATTR_UPDATE handler (kind 3 → the
  cached-attr store path), and the attr_version rule pinned: an update
  older than the cache's version is discarded (the setattr race from
  p75's attribution).
- Suppression: on a child-mutation path, the dir-attr invalidation is
  skipped when `fc->agentvfs_notify` is armed — the daemon's ATTR_UPDATE
  replaces it. Unarmed: stock behavior, byte-for-byte.
- No clamp on the reply timeouts (stock virtiofs already honors
  daemon-supplied timeouts at 30 s).

## 4. What the spike must show (kill conditions; wall is the bar, not ops)

The p77 trap is the reason the bar is wall-first:

1. Unit (no VM): ATTR_UPDATE encode/decode round-trip; push-site coverage
   (every mutator above queues exactly one deduped parent update per
   window); the coalesce window's dedup and the overflow→INVALIDATE_ALL
   path; conditional TTL at INIT (armed vs stock).
2. Live-guest spike (the p118 continuity spike's shape): channel armed,
   TTL 30 s: mutations under probe traffic land ATTR_UPDATEs; the guest
   never observes a dir mtime stale past the push lag; the swap-path
   INVAL records still land; umount/destroy clean.
3. Census A/B (detail-armed, the p113 cell shape — django linear first,
   then sphinx/pylint whose pip-install storms are the write-heavy home
   shape): bar = the repeat getattr+lookup class down ≥50% with wall not
   regressed past the noise band. Kill: wall regression past noise on any
   cell → the phase stops at the mechanism, exactly p77's ending.
4. The matrix flip (only after 1–3): a fresh gate14 column; red → revert
   within the day (the p79/p80/p92 discipline).

Sizing honesty: the addressable ceiling is ≈ ops −10…−18% (p74/p75);
at the p73 ops:wall ratio (−19.5% → −8.5%) that estimates wall −3…−6%.
If the census A/B cannot move the class, the phase is recorded as
sized-not-funded like p113 — the lever is the class, not the mechanism.

## 5. Explicitly out

- The fs-arm in-place rollback default change (an owner semantics call,
  not this phase; p118's note stands: the push is an acceleration, never
  the dependency).
- p40's MAP_SHARED / kept-open-fd dirty-page resurrection: stays
  witness-only — the push cannot invalidate the guest's OWN dirty pages,
  and no record kind here pretends otherwise.
- The block arm (retired from exploration 2026-10-17) and QEMU
  (regression-only).
- compound-CW: p113's own revisit note runs on the same sphinx/pylint
  census cells, but it is a separate lever with a separate bar.
