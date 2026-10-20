# p127 — post-swap cache priming over the notify channel (design + sizing gate)

Date: 2026-10-20. Status: PARKED ON EVIDENCE — the sizing spike ran and
the bars failed (below). The mechanism (§3) was never built; the spec
stays as the reopen condition's record.

Parent records: explore.md §6.10 p121 (the post-notify op profile:
revalidation is dead as a steady-state class; fh0 dir misses are 100%
first-touch), p95 ("the only lever — carrying dir caches across restore —
is below its blast radius"; written before the push channel existed),
p124 (the eager INVALIDATE_ALL empties the guest dcache at every swap),
p126 (epoch lazy invalidation — the dependency that makes priming
possible: dentries SURVIVE the swap, epoch-stale but re-stampable).

## 0. The observation

On reset shapes every rollback is followed by a cold-cache re-validation
storm: the re-exec'd workload re-walks the interpreter/library paths
(python, conda libs, /usr/bin — the hot set it cached across the whole
cell), each component costing a FUSE_LOOKUP round trip on the drain-cold
dcache. Under p124's eager shrink the bodies are GONE — nothing to save.
Under p126's lazy epoch the bodies SURVIVE, stamped with the old epoch —
the guest can re-arm them without a single wire round trip if the daemon
says which ones are still true.

The daemon knows exactly which ones are still true: it computes the
rollback delta itself. Everything NOT in the delta (and not an ancestor
of a delta path — the p123 restamp moves parent mtimes) is byte-identical
pre/post swap.

## 1. Why path-keyed (the p124 lesson)

p124 killed precise INVAL_ENTRY because nodeid identity shifts across the
swap (`fuse_ilookup(parent)` missed 103/105). Priming must not repeat
that: records carry PATHS, and the guest walks its own dcache from the
superblock root by NAME — dentry identity in the guest is the walk, not
the nodeid. A path that no longer resolves in the guest's cache is a
no-op (never an error).

## 2. Sizing spike (this phase's only deliverable)

`scripts/spike/p127-prime-sizing.sh` + `p127_prime_report.py`:

1. Run ONE pylint reset census cell (detail armed) on the p126 lazy
   kernel — the storm volume is posture-independent (epoch-stale
   revalidation issues the same LOOKUPs a shrink-forced miss does).
2. From the census streams, count the op classes in the [GO, GO+10 s]
   window after each rollback: lookup / getattr / fh0 readdirplus.
3. Absorption simulation (offline): the primable set = parent-dir paths
   of every pre-rollback lookup, minus delta paths and their ancestors.
   Count post-GO ops whose walk is fully covered by the primable set.
4. Price: absorbable ops × the measured per-op round-trip cost; compare
   against the post-GO window's step wall.

Pre-registered fund bars: post-GO storm ops ≥ 5% of the window's total
op count AND absorption ≥ 30% of the storm AND priced win ≥ 200 ms of
guest wall per rollback. Otherwise: record the numbers, park the
mechanism.

**VERDICT (2026-10-20, the spike ran)**: one detail-armed pylint reset
cell on the lazy kernel — post-GO 10 s windows carry 3.9k–10.7k lk+ga
ops (4.2–19.2% of window ops), but the absorbable share is **3.0–12.4%**
(the post-GO storm is the NEW lineage's first-touch work plus ENOENT
import probes, not a hot-set refill — the p95 first-touch floor extends
into the post-rollback window), pricing the primable win at **2.9–5.6 ms
per rollback**. All three bars fail: **PARKED**. Reopen condition: a
workload whose post-rollback phase re-touches a large stable hot set
(a long-lived server re-warming) would re-size this.

## 3. The mechanism (sketch — funded only by §2)

New notify record kind 4 PRIME_PATH:

    __u32 kind;          /* 4 = PRIME_PATH */
    __u32 namelen;       /* path bytes (relative to the mount root) */
    __u64 nodeid;        /* the path's CURRENT nodeid (hint for the
                            inode re-stamp; the walk is authoritative) */
    __u64 ttl_secs;      /* entry TTL to arm */
    /* u8 path[namelen]; then the 88-byte wire fuse_attr */

Guest apply: walk the dcache component-by-component from the mount root;
on full resolution, re-stamp the terminal dentry's `d_time` to the
current epoch and apply the carried attr under the p120 ctime
discard-older rule. No allocation on the walk; a miss anywhere stops the
record silently.

Daemon: a bounded hot-dir tracker (parent-dir path counts on
lookup/readdirplus serves, cap 4096, drop-new on overflow — cheap on the
serve path), and at swap end, AFTER the INVALIDATE_ALL batch, one prime
batch with the top-K (K ≤ 512) hot dirs whose subtree avoids the delta
∪ delta-ancestor set, attrs read from the POST-swap tree. Channel
ordering is FIFO, so the epoch bump lands before any prime record; the
apply-ack covers both batches.

Correctness edges: a primed path is only ever re-armed with post-swap
truth (attr) and only when content-identical across the swap (delta
exclusion); deleted paths are never primed and stay epoch-stale;
candidates are re-validated against the post-swap tree at batch-build
time (a path that vanished post-delta is dropped, not pushed).

## 4. Non-goals

Priming FILE dentries individually (the dir-walk coverage absorbs the
bulk; per-file primes multiply record count for the tail), readdir
content priming (no guest mechanism to inject a listing; a much larger
patch), priming across FORK children (the child's cache is cold at
restore — a different phase, if ever), and any change to the 30 s TTL
ladder.
