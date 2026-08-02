# EROFS (fscache and plain) for AgentVFS — integration analysis

- Status: analysis (recon-verified 2026-08-02); decision (2026-08-02):
  **not adopted in any form — the current design is kept**
- Parent: `docs/explore.md` Phase 9. Supersedes the earlier
  `erofs-fscache-analysis.md` / `erofs-only-analysis.md` pair.
- Questions: is EROFS-over-fscache a promising integration? Is plain
  EROFS (guest-mounted, no on-demand machinery) one?

## TL;DR

Both rejected; the current design is kept. Fscache needs machinery that
does not exist on stock kernels. Plain EROFS removes those blockers but
keeps the one that matters — a guest-visible EROFS base forces a
delta-only rewrite of the layer — for a cold-path-only win no gate calls
for. Recorded so a future evaluation starts from evidence, not intuition.

## Verified environment (2026-08-02)

`/boot/config-6.17.0-35-generic`; the guest boots the same stock distro
`vmlinuz` (`scripts/gate9c-firecracker.sh:389` — stock kernel BY SPEC).

- Present: `EROFS_FS=m` (+XATTR/ACL/SECURITY), `EROFS_FS_ZIP` with
  LZMA/DEFLATE/ZSTD, `EROFS_FS_BACKED_BY_FILE=y`, `FSCACHE=y`,
  `CACHEFILES=m`.
- Absent: `CACHEFILES_ONDEMAND`, `EROFS_FS_ONDEMAND` (fscache dead on
  stock), `CONFIG_NBD`, `CONFIG_BLK_DEV_UBLK` — so the earlier queued
  `nydusd nbd` + guest `nbd.ko` alternative is not stock either.
- Firecracker block (our fork,
  `src/vmm/src/devices/virtio/block/virtio/device.rs`): plain
  `File::open` backend, seek-end sizing, `VIRTIO_BLK_F_RO`, and
  `Block::update_disk_image` as a live base-swap hook. `mkfs.erofs` not
  installed on this host (erofs-utils).
- Scale anchor: the fixture base is an 876 KiB bootstrap plus ~34 MiB
  zstd blob (`/tmp/p0`); eager cross-host transfer is sub-second to
  seconds on LAN, not minutes.

## Why fscache fails (three blockers, each verified)

1. **Custom guest kernel** — `bind ondemand` is rejected without the
   absent on-demand configs, breaking the stock-kernel fixture every
   gate relies on.
2. **No VMM channel** — the cachefiles on-demand protocol is a
   same-kernel ABI: the guest's `/dev/cachefiles` fd is guest-kernel-only,
   neither QEMU's vhost-user-fs nor our Firecracker device carries
   cachefiles messages, and the vendored `FsCacheHandler` hardcodes
   `/dev/cachefiles` (`singleton.rs:144`) — host-side only as written.
   Guest adoption needs new guest userspace plus a blob data channel
   (vsock, virtio-net+HTTP, or a second virtio-fs export).
3. **Delta-only rewrite** — shared with plain EROFS; see below.

Red herring: `FsCacheReqHandler` is fuse-backend-rs's DAX-window hook,
and the vendored nydusd passes `None` for it
(`nydusd/src/virtiofs.rs:335-342`) — DAX is unwired on **both** VMMs,
both already measured at warm page-cache speed (Gate 7 C2).

## The shared structural blocker: delta-only

AgentVFS resolves every path through WorkingTree delta → base map →
`RafsSuper` (`src/agentvfs/src/vfs.rs:6-9`) — it always exports the full
merged tree. As an overlayfs upper it shadows any EROFS lower entirely,
so nothing is won without a delta-only mode (tombstones → overlay
whiteouts; `agentvfs.base_prefix`/`agentvfs.opaque` carriers remapped
onto overlayfs xattrs). A genuine redesign, not a config flag.

## Why plain EROFS fails the weighing

- **Placement A (guest-visible)** — A1: image over read-only virtio-blk;
  A2: v6 bootstrap + blob backing file over a second virtio-fs tag
  (`BACKED_BY_FILE=y`). Wins: cold metadata parsed in the guest kernel
  (the Gate 7 gap: 171 µs in-process readdir, 2.3–3.8× cold lookup/stat
  misses), base-fd/mmap stability across rollback (Gate 5's EIO narrowing
  gone for base files), base swap on restore without replug; A1 also
  makes warm data reads guest-page-cache native. Costs: the delta-only
  rewrite; guest mount orchestration (erofs.ko + overlayfs;
  `trusted.overlay.*` unverified — needs a spike); telemetry loss (base
  reads bypass the backend — gate log assertions go blind); A1
  additionally needs a cold-host image-transfer design (the 9d/9e memory
  lazy path is untouched and orthogonal).
- **Placement B (host-side read accelerator)** — the layer reads base
  files from a host-mounted EROFS instead of walking RAFS in userspace.
  No rewrite, no guest change — but the FUSE/vhost-user hop dominates
  guest-visible latency, so it moves none of the measured numbers; only
  daemon simplification.
- **The trigger never fired**: Gate 7 is 7/7 with metadata at
  parity-or-better; Gate 9c boot (1282–1294 ms) is dominated by ~1.0 s
  stock kernel init; Gate 9d's numbers (157–176 ms resume) are
  memory-path.

## The frame that was kept (why even the analysis is not AgentENV)

EROFS images were framed as derived, disposable read accelerators
regenerated from CAS manifests — the single-file CAS plus manifest stays
the source of truth, dedup stays file/chunk-granular, mutable state never
touches a block device. A read/distribution format for immutable bases,
not block-level COW. Even under that frame: rejected. The Track-B
rejection (explore.md revision 4, decision 8) is untouched either way.

## Decision (2026-08-02): not adopted

All EROFS directions are closed: fscache (on-demand kernel configs
absent), the backed-by-file and virtio-blk placements (delta-only rewrite
for a cold-path-only win no gate justifies), the host-side placement (no
measured win), `nydusd nbd` (NBD absent), ublk variants (absent). If a
future gate ever puts the base read path measurably over budget, this
document is the starting evidence for a fresh evaluation, not a standing
plan.
