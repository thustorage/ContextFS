# EROFS-over-fscache for AgentVFS — integration analysis

- Status: analysis (recon-verified 2026-08-02); decision: **stay parked**
- Parent: `docs/explore.md` Phase 9 ("EROFS-over-fscache stays parked")
- Question: is EROFS-over-fscache a promising integration direction, and how
  would it integrate?

## TL;DR

Full EROFS-over-fscache is **not** the right integration now, and the parked
decision stands — but for sharper reasons than it was parked with. The
projected win is cold-path-only and metadata-dominated, while the cost is
three pieces of *new* machinery: a custom guest kernel (Ubuntu ships neither
on-demand config), a guest-resident cachefiles daemon plus a data channel
**no VMM provides**, and a delta-only rewrite of the AgentVFS overlay
semantics. Two cheaper alternatives capture most of the same win with stock
kernels and no guest daemon. Recorded here so the next evaluation starts
from evidence, not intuition.

## What exists in the vendored tree (verified)

The full fscache daemon machinery survived the Gate 8 trim:
`service/src/fs_cache.rs` is a userspace daemon for the kernel's cachefiles
**on-demand** protocol — it *owns* `/dev/cachefiles` (`bind ondemand`,
`fs_cache.rs:263-317`), runs an Open/Close/Read loop (`:356-442`), resolves
the guest's `fsid=<domain_id>` mount key against pre-registered blob cookie
keys (`:444-467`), and answers READs from the blob cache
(`fetch_range_uncompressed`, `:685-757`). CLI: `nydusd singleton --fscache
<dir>` (`nydusd/src/main.rs:176-202`).

Two corrections to the record:

1. **`FsCacheReqHandler` is a red herring.** The trait nydusd imports is
   fuse-backend-rs's *DAX-window* map/unmap hook (its own doc comment says
   so), and the vendored nydusd passes `None` for it
   (`nydusd/src/virtiofs.rs:335-342`). DAX is therefore **unwired on both
   VMMs** — explore.md's "DAX via FsCacheReqHandler, already present in the
   vendored backend" overstates it (corrected in the Phase 9 bullet).
2. **The on-demand path cannot even boot on today's kernels.** The gate
   host (and the guest — same distro image) is Ubuntu 6.17 with
   `CONFIG_FSCACHE=y`, `CONFIG_CACHEFILES=m`, `CONFIG_EROFS_FS=m` but
   `# CONFIG_CACHEFILES_ONDEMAND is not set` and
   `# CONFIG_EROFS_FS_ONDEMAND is not set`
   (`/boot/config-6.17.0-35-generic`). `bind ondemand` is rejected by such
   a kernel — so a custom guest kernel is a **hard prerequisite**, breaking
   the stock-distro-kernel fixture every gate (and Gate 9c's boot-time
   component breakdown) relies on.

## The load-bearing structural finding: there is no VMM channel

The cachefiles on-demand protocol is a **same-kernel ABI**: requests
materialize on the `/dev/cachefiles` fd of the kernel that mounted EROFS.
For a guest EROFS mount that fd exists only in the *guest* kernel. Neither
QEMU's `vhost-user-fs-pci` nor our Firecracker device carries cachefiles
messages — fscache is not a vhost-user concept (our device forwards hiprio
+ request queues to the backend as FUSE frames; config space is tag +
queue count; there is nothing to "wire"). The vendored `FsCacheHandler`
hardcodes `/dev/cachefiles` (`singleton.rs:144`) and is host-side-only as
written.

Consequence: guest adoption requires **new guest userspace** — either a
nydusd-like daemon in the guest (whose `BlobCacheMgr` then needs a blob
channel: vsock, virtio-net+HTTP, or a second virtio-fs export of the blob
dir), or a minimal new guest agent implementing the 3-opcode protocol
(`fs_cache.rs:54-60`) and fetching chunks from the host. This is the
biggest hidden cost.

## The second structural finding: a design collision with the layer

AgentVFS resolves every path through WorkingTree delta → WorkingTree base
map → `RafsSuper` (`src/agentvfs/src/vfs.rs:6-9`) — it *always* exports the
full merged tree. As an overlayfs upper that is fatal to the design: every
lookup succeeds in the upper, the EROFS lower is never consulted, and
nothing is won. Adoption requires a **delta-only mode** of the layer (no
`RafsSuper` in resolution; tombstones → overlay whiteouts; the
`agentvfs.base_prefix`/`agentvfs.opaque` carriers remapped onto overlayfs
semantics) — a genuine redesign of the in-crate overlay logic, not a
config flag. (Kernel copy-up would then read lower → write upper without
the backend seeing base data.)

## Semantic interactions (if it were adopted)

- **Rollback (Gate 5) mostly improves**: the immutable lower never changes
  across rollback; the pinned-fd-EIO narrowing disappears for base files;
  EROFS handles/mmaps stay valid trivially. Atomic invalidation still
  applies to the virtiofs upper only.
- **Telemetry loss is real**: base reads stop reaching the backend — no
  fetch metrics, no prefetch signal, and every gate assertion that greps
  nydusd logs for base I/O goes blind.
- **Snapshot/fork is benign, one nuance**: the DEVICE_STATE blob is
  untouched (it carries only the layer's state); EROFS page-cache pages are
  ordinary guest RAM and dedup across children in mem.pack (a small fork
  win). Nuance: the guest's cachefiles backing dir on tmpfs inflates
  memory snapshots with base data; on a disk it's a third device to manage.
- **The 9d hazard class is unchanged** (it is about backend DMA into guest
  RAM; EROFS only shrinks the exposure surface).

## Honest buy/cost against the gate numbers

Wins, all **cold-path, metadata-dominated**:

- Cold metadata-heavy walks: the layer's readdir is 171 µs/100-child dir
  in-process vs the 10.8 µs ext4 floor, and Gate 7's rep-1 cold misses hit
  2.3–3.8× on lookup/stat. EROFS parses metadata in the guest kernel from
  a ~1 MB bootstrap — readdir/lookup/stat approach native after one
  metadata fetch. (Against *stock nydusd* the layer is already at
  0.986–1.502× readdir, 0.693–0.850× stat — the win is vs both.)
- Cold boot: maybe 100–300 ms of the fs-driven remainder — worth
  measuring, not transformative (Gate 9c's 1282–1294 ms is dominated by
  ~1.0 s of stock kernel boot).
- Gate 9d's headline numbers do not move (resume 157–176 ms and
  ~16.8 MB/child are memory-path numbers).

No win: warm data reads (already page-cache speed, C2), warm metadata
(FUSE caches within the 1.0 s timeouts; Gate 5's zero-timeout finding is a
cheaper lever), fork cost (scales with divergence already).

Costs: custom guest kernel; guest-resident daemon + data channel;
delta-only layer rewrite; `trusted.overlay.*` verification on the virtiofs
upper (unverified — needs a spike); telemetry loss; second mount stack +
cache-dir placement. (On-demand ABI stable since 5.19 — low protocol risk;
jailer impact nil.)

**"Firecracker has no DAX" is not the differentiator it appears**: the
vendored nydusd passes `None` for the DAX hook on QEMU too — both VMMs
already run the same no-DAX path, and Gate 7 measured it at page-cache
speed warm.

## Decision and the queued alternatives

The parked decision stands: the triggering condition ("adopt if Phase 7
shows the base read path blows the budget") failed — Gate 7 re-run is 7/7
with metadata at parity-or-better, and Gate 9c/9d show Firecracker's fs
path is not the bottleneck (boot dominated by kernel init; resume
dominated by the memory path).

If a future Firecracker gate does put the base read path over budget,
evaluate **in this order** before reaching for fscache:

1. **EROFS-backed-by-file over a raw virtio-fs export** — stock kernel
   (`CONFIG_EROFS_FS_BACKED_BY_FILE=y` is set on Ubuntu 6.17), no guest
   daemon, no on-demand configs: the guest mounts the v6 bootstrap with
   the blob as backing file from a second virtio-fs tag. Metadata moves
   into the guest kernel (the bulk of the measured cold win); data stays
   bulk virtio-fs reads.
2. **Vendored `nydusd nbd`** (`nydusd/src/main.rs:628-660`,
   `service/src/block_nbd.rs`, already compiled) + guest `nbd.ko` over
   virtio-net — lazy block-level base, fully host-side daemon, stock
   guest kernel.
3. Only if both fail: full EROFS-over-fscache per this document —
   accepting the custom kernel, the guest daemon, and the delta-only
   layer mode as a dedicated phase with its own spec and gate.
