# DAX guest kernel (vmlinuz-dax)

The agentvfs-fc DAX window needs a patched guest kernel. The stock Ubuntu
kernel deadlocks under real DAX load; this directory carries the fix.

## The deadlock (upstream, unfixed as of 6.17/7.x)

`fuse_dax_inode_cleanup()` sends `REMOVEMAPPING` **synchronously**
(`fuse_simple_request` → `request_wait_answer`). Eviction can run inside the
virtio-fs completion worker (`virtio_fs_requests_done_work → fuse_request_end
→ fuse_release_end → iput → evict`), and the removemapping reply can only be
processed by that same worker → self-deadlock. Once the worker wedges, every
later FUSE request from any context (e.g. `drop_caches`) blocks forever.
Captured live in gate13 (sysrq-t): both the wedged kworker and a second task
blocked in `fuse_send_removemapping`; the host daemon had already received
and answered the unmaps — the guest simply never ran the completion.

## The patch: async removemapping (fuse-dax-async-removemapping.patch)

`fs/fuse/dax.c` only, ~100 lines, contained to the evict path:

- `inode_reclaim_dmap_range()` now queues REMOVEMAPPING as a **forced
  background request** (`fuse_simple_background` + `args.force` +
  `args.nocreds`), so it never blocks — neither on the reply nor on
  `fc->blocked_waitq` congestion. This is the same fire-and-forget idiom
  upstream already uses for `FUSE_RELEASE` (`fuse_file_put`).
- Ranges return to the guest free pool from the request **end callback**
  (`fuse_dax_rm_end`), i.e. only after the daemon has acked the unmap — so
  a window offset can never be reused before the host tore the old mapping
  down (the reuse race a naive deferral would open).
- `fuse_abort_conn()` + `fuse_wait_aborted()` run before
  `fuse_mount_destroy()` at unmount, so the end callback always runs
  (possibly with an error) while `fm`/`fc`/`fc->dax` are still valid — no
  extra references, no UAF. On `-ENOTCONN`/OOM the unmap is dropped and the
  ranges recycle immediately; the stale host window slot is overwritten by
  the next setupmapping or torn down at unmount.
- The reclaim path (`dmap_removemapping_one`, fault context) stays
  synchronous — blocking there is safe and required.

## p102: reclaim-nowait (fuse-dax-reclaim-nowait.patch)

`fs/fuse/dax.c` only, rides the base stack unconditionally. The second
wedge class, captured by the p98/p99 probe arc (v29 gate, then twice more
at p101 N=8 scale): the reclaim worker parked in `dax_break_layout`'s
`wait_page_idle` on one stubborn inode (a permanently busy page —
`folio_ref_count - folio_mapcount != 0` with no in-flight holder), the
free list pinned at 0, and every later fault/read sleeping on
`range_waitq` (v29's `python` hung-task) — while the worker's list-rotate
never advances past the stuck list head.

- `lookup_and_reclaim_dmap` (worker-only caller) now uses
  `dax_break_layout(..., NULL)`: cb=NULL is the upstream non-blocking
  form — the first busy page answers `-ERESTARTSYS` instead of waiting.
- `try_to_free_dmap_chunks` treats `-ERESTARTSYS` as skip: the range was
  already rotated to the busy-list tail, so the pass moves on to the next
  range; a full rotation without a free ends the pass (no spin).
- `fuse_dax_free_mem_worker` backs off to 100 ms when a pass freed
  nothing (was: unconditional 1 ms requeue); progress still requeues at
  1 ms. `try_to_free_dmap_chunks` now returns the freed count.
- Net effect: a permanently-unfreeable range costs its 2 MiB of window
  instead of the whole guest's DAX path; transiently busy inodes are
  retried every pass. The evict/truncate path keeps the waiting
  `fuse_dax_break_layouts`.
- The p98 probe (v4) rides on top and counts `skip_busy` — a sustained
  nonzero rate with `free==0` is the post-fix degraded state to report.

## Build / install

`build-guest-kernel.sh` (vanilla 6.17.13 + patch, config from the stock
Ubuntu guest config with `CONFIG_VIRTIO_FS=y`, no debug info):

    bash benchmarks/agent-state/kernel-dax/build-guest-kernel.sh
    # installs /mnt/disk/agentstate/fc-fixture/vmlinuz-dax

gate13 (`scripts/gate13-dax-window.sh`) and the FC adapter
(`benchmarks/agent-state/adapters_fc.py`) pick `vmlinuz-dax` automatically
for DAX runs when present; `G13_KERNEL` / `AGENTVFS_FC_KERNEL` override.
The `-dax` kernel has virtiofs built in, so the initramfs skips the
`virtiofs.ko` copy/insmod (both scripts detect this via the kver regex not
matching).

## p73 B1: compound read-only open (fuse-compound-ro.patch)

`fs/fuse/{file.c,fuse_i.h,inode.c}`, ~240 lines, stacked ON the dax patch:

- New vendor opcode `FUSE_COMPOUND_RO` (0x41470001, outside upstream's
  range — both ends are ours) negotiated by INIT flags2 bit 40
  (`FUSE_AGENTVFS_COMPOUND_RO`, guest offers, daemon intersects). One round
  trip replaces an RO small-file (≤128 KiB) open + reads + flush + release
  chain: the reply writes the whole file into fresh page-cache folios
  attached with KEEP_CACHE under an fh-0 handle (the no_open shape — no
  FLUSH/RELEASE ever sent; reads, mmaps, and lseeks serve locally).
- Exact fill or decline: any reply whose `content_size` ≠ the guest's
  i_size (incl. the daemon's empty per-file decline) falls back to the
  stock open — the compound must never break an open, and ENOSYS marks the
  feature off for the mount.
- Folios live off the mapping until the reply succeeds, so unwinding never
  has to remove cached content; a raced filler keeps its own copy
  (`filemap_add_folio` EEXIST).

Build the variant (leaves vmlinuz-dax untouched):

    COMPOUND_RO=1 bash benchmarks/agent-state/kernel-dax/build-guest-kernel.sh
    # installs /mnt/disk/agentstate/fc-fixture/vmlinuz-compound

The two variants share the build tree; the script fails loudly if asked to
build dax on a compound-patched tree (revert with `patch -p1 -R` or
re-extract).

## p94: compound S_DAX skip (fuse-compound-dax-skip.patch)

Rides the compound stack unconditionally (not a variant): never offer the
compound opcode for an S_DAX inode — the daemon declines those
unconditionally, so the attempt is a guaranteed-wasted round trip. The skip
sits INSIDE the compound patch's `file.c` context, which is why the build
script probes the stack top-first (skip applied ⇒ compound underneath): a
bare compound reverse-check misfires with skip applied, and re-applying
compound then fuzz-matches duplicate anchors and corrupts `file.c` (the
p98 guard hole, found and fixed 2026-09-01).

## p77: attrcache variants (fuse-attrcache-keep.patch, fuse-atime-cache.patch)

`ATTRCACHE=1` (→ `vmlinuz-attrcache`) / `ATIME_ONLY=1` (→
`vmlinuz-atimeonly`, the §4bl bisect arm): the getattr-storm fix — atime
joins the cache mask and `fuse_dir_changed` stops invalidating dir attrs.

## p98: reclaim-wedge probe (fuse-dax-reclaim-probe.patch)

`PROBE=1` (→ `vmlinuz-daxprobe`): §4cj/§4ck wedge instrumentation on top of
the compound stack — file-static counters, a 1 Hz ratelimited state dump
(gated on `free==0` at the worker site so healthy cells emit nothing),
range-waitq waiter sites, async-removemapping send/complete accounting, and
reclaim stage markers. The build script REVERTS the probe patch on exit so
the shared tree stays at the compound stack; a non-probe build fails loudly
if the probe patch is left applied. The harness consumes the stream:
`wait_done` in `adapters_fc.py` fails a cell in seconds on ≥2 `daxprobe[`
lines or any khungtaskd line and archives `run/wedge-evidence.txt` (§4cm),
and `_scan_fork_children` does the same for fork children (§4cs). Probe v5
adds the ratelimited `daxprobe[skip]` skip-busy report and the (inert in
our guests) `daxprobe[umount]` end-of-life dump; both sites are evidence,
excluded from the wedge count (§4cs).

    PROBE=1 BASE_CONFIG=/mnt/disk/agentstate/kbuild/config-6.17.13-dax-base \
      bash benchmarks/agent-state/kernel-dax/build-guest-kernel.sh
    # installs /mnt/disk/agentstate/fc-fixture/vmlinuz-daxprobe

## p118: notify channel (fuse-notify-queue.patch)

`NOTIFY=1` (→ `vmlinuz-notify`): the device-initiated invalidation push
channel, top of the compound stack. The guest offers INIT flags2 bit
`FUSE_AGENTVFS_NOTIFY` (1<<41) and, when the daemon advertises it back,
posts a 4-LISTEN pool on the hiprio queue (`FUSE_AGENTVFS_NOTIFY_LISTEN`
0x41470002, raw scatterlist cookies beside the FORGETs — the cookie's
in-header opcode tells the done-work branches apart). The notify-armed
daemon (`AGENTVFS_NOTIFY=1`) parks them and completes one per
invalidation batch (first consumer: the swap paths); a reply is an
ordinary FUSE reply — `OutHeader ‖ batch header ‖ records`, `kind 1`
INVAL_ENTRY mapped onto `fuse_reverse_inval_entry`, `kind 2`
INVAL_INODE onto `fuse_reverse_inval_inode`, `INVALIDATE_ALL` (the
daemon's overflow escape) onto `shrink_dcache_sb`. `-ECONNABORTED`
(the daemon's DESTROY teardown) frees the cookie, never reposts.
Bit-not-negotiated → never posted: byte-for-byte stock. Like the
compound stack, the patch STAYS applied; building any other variant on
a notify-patched tree fails loudly (the guard mirrors the compound
one).

    NOTIFY=1 BASE_CONFIG=/mnt/disk/agentstate/kbuild/config-6.17.13-dax-base \
      bash benchmarks/agent-state/kernel-dax/build-guest-kernel.sh
    # installs /mnt/disk/agentstate/fc-fixture/vmlinuz-notify

## p120: notify phase 2 (fuse-notify-attrupdate.patch)

`NOTIFY2=1` (→ `vmlinuz-notify2`): the invalidate→update half of the
p75 revalidation-class fix, on top of the notify stack. Two pieces:
kind-3 ATTR_UPDATE records (the daemon's post-mutation parent-dir
attr pushes, `len` = the TTL seconds for the refreshed entry) apply
through `fuse_agentvfs_attr_update` — cached attrs refreshed IN PLACE
under the ctime discard-older rule (a reply-path update that raced
ahead of the push wins; the helper's attr_version bump also
snapshot-stales the guest's own pre-push in-flight replies), dirs
only, no dentry or page-cache effect; and `fuse_dir_changed_local`
suppresses the stock invalidate-the-parent on the six LOCAL
child-mutation sites when the channel is armed (the reverse-inval
path keeps its invalidation — an out-of-band swap has no push
covering it). Unarmed mounts are byte-for-byte stock. Needs the
p120-phase-2 daemon (the TTL-carrying ATTR_UPDATE encoder). The
patch STAYS applied like notify; any other variant on a
notify2-patched tree fails loudly (guard first in the stack order).

    NOTIFY2=1 BASE_CONFIG=/mnt/disk/agentstate/kbuild/config-6.17.13-dax-base \
      bash benchmarks/agent-state/kernel-dax/build-guest-kernel.sh
    # installs /mnt/disk/agentstate/fc-fixture/vmlinuz-notify2

## p120 flip: notify2probe (the harness fs-arm default)

`NOTIFY2PROBE=1` (→ `vmlinuz-notify2probe`): the notify2 stack plus the
p98 reclaim probe on top (applied for the build, reverted at exit — the
tree returns to the notify2 stack). This is the harness fs-arm default
since the p120 phase-2 flip (2026-10-18): the flip loses no wedge
instrumentation the daxprobe default carried.

    NOTIFY2PROBE=1 BASE_CONFIG=/mnt/disk/agentstate/kbuild/config-6.17.13-dax-base \
      bash benchmarks/agent-state/kernel-dax/build-guest-kernel.sh
    # installs /mnt/disk/agentstate/fc-fixture/vmlinuz-notify2probe

## p126: epoch lazy invalidation (fuse-notify-lazy-inval.patch)

`LAZY=1` (→ `vmlinuz-notify2lazy`) / `LAZYPROBE=1` (→
`vmlinuz-notify2lazyprobe`, the lazy stack plus the p98 reclaim probe):
on top of the notify2 stack. The guest offers INIT flags2 bit 42
(`FUSE_AGENTVFS_NOTIFY_LAZY`); when the daemon advertises it back
(`AGENTVFS_NOTIFY_LAZY`, default ON), the notify apply path swaps the
INVALIDATE_ALL batch's synchronous `shrink_dcache_sb` for the stock
`fc->epoch` bump — `fuse_dentry_revalidate`'s epoch gate lazily
invalidates every pre-bump dentry on next use, so the ~330 ms eager
shrink collapses to an atomic increment and the p124 apply-ack wait
completes instead of outliving its bound. Either side lacking the bit =
the eager shrink, byte-identical to p124. The patch STAYS applied as the
new top-of-stack; building any other variant on a lazy-patched tree
fails loudly (revert `fuse-notify-lazy-inval.patch` first).

    LAZYPROBE=1 BASE_CONFIG=/mnt/disk/agentstate/kbuild/config-6.17.13-dax-base \
      bash benchmarks/agent-state/kernel-dax/build-guest-kernel.sh
    # installs /mnt/disk/agentstate/fc-fixture/vmlinuz-notify2lazyprobe

## DAX read-only release-less open (fuse-relless-open.patch)

`RELLESS=1` (→ `vmlinuz-relless`) / `RELLESSPROBE=1` (→
`vmlinuz-rellessprobe`, plus the p98 reclaim probe, reverted at exit):
on top of the lazy stack. The guest offers INIT flags2 bit 43
(`FUSE_AGENTVFS_RELLESS`). When the daemon advertises it back and returns
FOPEN bit 8 on a read-only open, `fuse_file_open` drops `ff->args`, putting
the file on the stock no_open lifecycle: no daemon handle, no close-time
FLUSH or RELEASE. DAX setupmapping remains inode-keyed and does not consume
the handle.

The daemon grants this only for `O_RDONLY`, sealed base, non-scratch,
non-deleted files whose DAX layout is actually mappable. Writable opens,
copied-up files and dedup-fragmented/unmappable files keep the normal
handle path. No page-cache folios are attached, so the p91 compound/DAX
conflict does not apply. `llseek` keeps the existing daemon `ENOSYS`
fallback rather than adding a sparse-semantic approximation.

    RELLESS=1 BASE_CONFIG=/mnt/disk/agentstate/kbuild/config-6.17.13-dax-base \
      bash benchmarks/agent-state/kernel-dax/build-guest-kernel.sh
    # installs /mnt/disk/agentstate/fc-fixture/vmlinuz-relless
    RELLESSPROBE=1 BASE_CONFIG=/mnt/disk/agentstate/kbuild/config-6.17.13-dax-base \
      bash benchmarks/agent-state/kernel-dax/build-guest-kernel.sh
    # installs /mnt/disk/agentstate/fc-fixture/vmlinuz-rellessprobe
