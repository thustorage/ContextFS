# Phase 13 — virtio-fs DAX window for agentvfs-fc (Firecracker)

- Status: implementation + gate13 spike
- Date: 2026-08-13
- Precedents: `docs/explore.md` "What Remains Open" (DAX bullet, re-ranked
  2026-08-13); the §4b residual attribution in
  `benchmarks/agent-state/baselines-config.md` (per-op FUSE/vhost-user
  round-trips are the surviving ~3.3× on fs+mm-mixed steps); FlacIO
  (FAST'25 liu-yubo) factor analysis — the in-place page cache beats
  trace-accurate prefetch 24–50% vs 9–23%.

## Goal

Guest data reads and mmaps of RAFS-base files map host blobcache pages
directly into guest physical memory — zero FUSE/vhost-user round trips per
access. Metadata ops and overlay (mutated) files stay on the existing FUSE
path. This is the only reducer that attacks the §4b residual without
abandoning the file-granular claim (contrast: the parked block-backing
variant).

## Design

### Transport and protocol

- virtio-MMIO (9c scope: PCI stays out). The FC fork implements the virtio
  1.2 MMIO shared-memory registers (SHM_SEL/LEN/BASE) backed by one window
  per fs device (region id 0 = VIRTIO_FS_SHMCAP_ID_CACHE). The guest needs a
  PATCHED kernel: upstream virtio-mmio shmem + virtio-fs DAX exist, but the
  upstream eviction path deadlocks (see "Guest kernel" below) — gate13 runs
  `vmlinuz-dax` (6.17.13 + async-removemapping patch, virtiofs built in).
- The window is a memfd created at device construction, mmap'd MAP_SHARED,
  carved a 2 MiB-aligned GPA from the ResourceAllocator's 64-bit MMIO space,
  and registered as its own KVM memslot — deliberately NOT part of
  GuestMemoryMmap, so it is excluded from RAM snapshots (the page-cache
  elision the Phase 11/12 notes deferred: DAX-backed file pages never enter
  the memory image) and from the uffd memsnap path.
- Map/unmap protocol: generic vhost-user SHMEM_MAP / SHMEM_UNMAP backend
  requests (BackendReq ids 9/10, `VhostUserMMap` payload). The guest never
  sees these; QEMU's FS_SLAVE_IOMAP encoding is not needed. The vendored
  `vhost` 0.15.0 patch (`src/vendor/rust-vmm/`) adds the message ids, the
  payload struct, `Backend::shmem_map/unmap`, and the `SHMEM` protocol
  feature bit (0x0040_0000); the FC fork's `vhost` 0.17 parses them natively.
- REPLY_ACK is advertised by the daemon when DAX is on, so SHMEM_MAP waits
  for the VMM's mmap to complete — the fence that makes the restore-time
  re-map (below) complete before the guest can resume.

### Guest kernel: the completion-worker removemapping deadlock

Upstream `fuse_dax_inode_cleanup()` sends REMOVEMAPPING **synchronously**
(`fuse_simple_request` → `request_wait_answer`), and eviction can run inside
the virtio-fs completion worker (`virtio_fs_requests_done_work →
fuse_request_end → fuse_release_end → iput → evict`). The reply can only be
processed by that same worker → self-deadlock; once it wedges, every later
FUSE request from any context blocks forever. gate13 v31 captured it live
(sysrq-t): the kworker wedged in `fuse_send_removemapping`, init's
`drop_caches` blocked behind it, while the daemon had already received and
answered the unmaps — the host stack (FC fork + daemon) was never at fault;
instrumenting the kick path was a dead end. Unfixed upstream as of 6.17/7.x
(the 2019 out-of-tree reclaim optimizations were never merged for the same
deadlock risk).

The fix (`benchmarks/agent-state/kernel-dax/fuse-dax-async-removemapping.patch`,
vanilla 6.17.13, `fs/fuse/dax.c` only, ~100 lines): the evict path queues
REMOVEMAPPING as a **forced background request** (`fuse_simple_background` +
`force`/`nocreds` — the same fire-and-forget idiom as `FUSE_RELEASE`), so it
never blocks on the reply or on `fc->blocked_waitq`. Ranges return to the
guest free pool from the request **end callback**, i.e. only after the daemon
ack — a window offset is never reused before the host tore the mapping down
(the reuse race a naive deferral would open). Unmount safety comes free:
`fuse_abort_conn` + `fuse_wait_aborted` run before `fuse_mount_destroy`, so
the end callback always fires while fm/fc are valid. The reclaim path
(`dmap_removemapping_one`, fault context) stays synchronous — blocking is
safe and required there. The kernel is built by
`kernel-dax/build-guest-kernel.sh` → `/mnt/disk/agentstate/fc-fixture/
vmlinuz-dax`; virtiofs is built in, so the initramfs skips the module.

### Per-inode DAX (`-o dax=inode`), not always-on

The guest kernel dispatches read/write/mmap by `FUSE_IS_DAX(inode)`,
and with `dax=inode` mounts an inode is DAX only when the daemon marks it
`FUSE_ATTR_DAX` in lookup/getattr attr flags (gated on the INIT-negotiated
PERFILE_DAX bit 33, echoed via flags2 — INIT_EXT is negotiated for that).
AgentVfs marks exactly the base-backed regular files (`entry_for`). Overlay
files are never marked, so overlay reads/writes stay on the plain FUSE path
byte-identically. This replaces the original "decline overlay
setupmapping with ENOSYS" sketch — ENOSYS on a DAX inode's read fault would
fail the read outright (upstream fuse DAX has no per-file fallback).

The flip side (gate13 v32 bug): `copy_up` on a write-intent open flipped a
base file to Overlay **while the guest inode still carried S_DAX** — the
guest cannot un-mark a live inode, so the next read's SETUPMAPPING hit the
overlay guard and read(2) returned ENOSYS. Since the guest caches S_DAX,
the daemon can never allow a DAX-marked inode's backing to flip. v1 rule:
`copy_up` declines mutation of base regular files with EACCES when DAX is
on (`dax_enabled && is_reg`) — base files are immutable under a DAX mount,
fail-fast at open(O_WRONLY)/truncate/setattr/link/xattr/rename, loudly
logged. Directory copy-up is unaffected (dirs are never DAX-marked), so
creating new files in base dirs (pyc caches, build outputs) keeps working.

fuse-backend-rs 0.14 already had `Entry.attr_flags`, `FUSE_ATTR_DAX`, and
`FsOptions::PERFILE_DAX`; the vendor patch adds only
`FileSystem::map_alignment()` (log2 alignment, 21 = 2 MiB), the INIT reply
plumbing, and two `Vfs` forwarders (`init` union of backend DAX bits,
`map_alignment`) — upstream `Vfs` discarded backend init() returns, which
is why the first spike run negotiated nothing.

### Backend map pipeline (`AgentVfs::setupmapping`, vfs.rs)

1. Reject WRITE mappings (EACCES, loud log — see "write hole" below).
2. Resolve node → RAFS inode (path walk; v6 direct mode resolves regular
   files only through their parent).
3. Clamp the request to the file size — the kernel rounds ranges to 2 MiB
   and commonly overshoots EOF; rejecting that EINVALs every read (spike
   v2/v3 failure).
4. Gather the covering chunks: range filter in FILE-offset space (chunk
   `file_offset` is accumulated from uncompressed sizes — the v6
   `BlobChunkInfo` trait exposes no file offset), contiguity verified in
   blob (uncompressed-offset) space. Spike v1/v2 mapped `map_start` as the
   fd offset — wrong for every file not starting the blob; the content
   oracle test (`tests/dax.rs`) locks this.
5. Materialize the exact chunk bytes via `fetch_range_synchronous` BEFORE
   mapping — a cache hole would serve zeros through DAX (the corruption
   class this phase must be provably free of).
6. Map the blobcache `.blob.data` fd at the chunk's uncompressed offset;
   clamp the map end to the page holding the last chunk byte — mapping
   further could expose pages wholly past the cache file's end (guest touch
   → host SIGBUS).
7. One SHMEM_MAP per setupmapping (page granularity is the only host
   constraint; the FC validator checks page alignment of
   shm_offset/len/fd_offset).

### Image format requirement

`nydus-image create --compressor none`. (v6 chunks are inherently
4 KiB-aligned in the blob — `aligned_chunk` is forced for v6 — which is
what mmap needs; the 4 KiB stride padding also keeps each file's tail page
zero-filled, so no cross-file byte leakage into partial EOF pages.)
Compressed blobs are not DAX-mappable; the fixture builds a separate
`boot-dax.rafs` + `blobs-dax/` variant so the record fixture is untouched.
`--batch-size` (batched sub-4 KiB chunks) is incompatible with DAX — not
used by the harness.

### Mapping registry + restore-time re-map

The DAX window is not in the RAM image, but the guest's dax mapping table
IS — so after a restore the guest would read zeros from a fresh, empty
window. (The alternative — pre-capture drop of guest mappings — is dead on
arrival: long-lived processes hold their code pages in DAX VMAs, and those
mappings are unevictable by drop_caches.) Instead:

- The daemon records every setupmapping as `DaxMapRec { node, foffset, len,
  moffset }`, drops records on removemapping, and serializes the set into
  the device-state blob (`StateBlob.dax_mappings`, serde-default for v1
  blob compat).
- On restore, `restore_state` stashes the records pending; the daemon
  re-runs the full map pipeline (re-resolve, re-materialize, SHMEM_MAP at
  the same window offsets) when BOTH the blob and the backend-req channel
  have arrived (FC restore order: blob first, channel second — the
  `set_backend_req_fd` hook fires the re-map; REPLY_ACK fences it before
  resume). Any re-map failure fails the LOAD loudly.
- FC side: the restore path must NOT re-allocate the window GPA — the
  snapshot serializes the resource allocator with the range already taken
  (the boot path carves it from `past_mmio64_memory`), so an ExactMatch
  re-allocation collides ("Invalid state transition … from Allocated",
  gate13 v32/v33). `create_dax_window` follows the MMIO-device idiom on the
  restore path: re-register at the persisted GPA, skip the allocator.

### v1 narrowings (recorded, not hidden)

- **Write hole**: base regular files are immutable under a DAX mount. Any
  mutation (open(O_WRONLY), truncate, setattr, link, xattr, rename — all
  the `copy_up` triggers) fails EACCES at the copy-up guard, loudly logged;
  a WRITE setupmapping that somehow still arrives (e.g. MAP_SHARED|
  PROT_WRITE on a writable fd opened before the mark — unreachable in the
  harness) is declined EACCES too. Workloads that create NEW files in base
  dirs are unaffected (directory copy-up proceeds; new files are overlay
  files on the plain FUSE path). Closing the hole means writable DAX with
  copy-up + dirty tracking at checkpoint — a separate phase.
- DAX covers base files only; overlay files (the mutated minority) keep the
  FUSE path.
- The metadata path (lookup/stat/readdir) is untouched by this phase —
  multi-queue serving waits on the rename-stable overlay identity step.
- Blob-cache double occupancy ends for mapped ranges, but the guest page
  cache never holds DAX file pages — memory accounting shifts accordingly.
- Requires the patched guest kernel (`kernel-dax/`); the stock kernel
  deadlocks (above).

## Files

- FC fork (`thirdparty/firecracker`, branch `virtio-fs-device`):
  `fs/device.rs` (DaxWindow, req handler, KVM slot), `fs/persist.rs`
  (window size + GPA in the device state), `transport/mmio.rs` (SHM
  registers), `devices/virtio/device.rs` (ShmemRegion threading),
  `vstate/vm.rs` (non-DRAM memslot registration), `vmm_config/fs.rs` +
  api_server (`dax_window_size_mib`).
- Backend: `src/vendor/rust-vmm/vhost` (SHMEM_MAP/UNMAP + SHMEM bit),
  `src/vendor/rust-vmm/fuse-backend-rs` (map_alignment hook + Vfs
  forwarders), `src/vendor/nydus/nydusd/src/virtiofs.rs` (FsCacheReqHandler,
  SHMEM/REPLY_ACK advertisement, restore triggers),
  `src/vendor/nydus/storage/src/cache/mod.rs` (suffix re-export),
  `src/agentvfs/src/vfs.rs` (setupmapping/removemapping, registry,
  copy_up DAX guard, save/restore plumbing), `src/agentvfs/tests/dax.rs`
  (8 tests).
- Guest kernel: `benchmarks/agent-state/kernel-dax/`
  (fuse-dax-async-removemapping.patch, build-guest-kernel.sh, README).
- Harness: `benchmarks/agent-state/fc_fixture.sh` (`--dax` variant pack +
  `irfs-dax.cpio.gz`, module-optional initramfs), `adapters_fc.py`
  (`AGENTVFS_FC_DAX`, `AGENTVFS_FC_DAX_WINDOW`, `vmlinuz-dax` default for
  DAX runs).
- Gate: `scripts/gate13-dax-window.sh`.

## Gate 13 checks

B1 mount+negotiation, content oracle; B2 frozen-daemon read (SIGSTOP proof:
no FUSE round trip, dmap reuse); B3 drop_caches → REMOVEMAPPING lifecycle +
write-hole loudness + post-churn re-read; B5 snapshot → File-backend restore
→ content correct via the re-mapped window.

Results: **14/14 PASS, two consecutive runs** (gate13 v35, v36; 2026-08-14).
Notable spike fixes en route: per-inode DAX semantics (ENOSYS → attr-mark),
file-offset chunk resolution (v2/v3 EINVAL/wrong-bytes), wire flags
translation (the 0x2 READ bit is invalid on the wire), the upstream
completion-worker removemapping deadlock (guest kernel patch), the copy-up
S_DAX-flip ENOSYS (mutation guard + `dax_prefixes`), the restore-time GPA
re-allocation collision, and the backend-req thread spawn-after-send
circular wait. A/B numbers: `benchmarks/agent-state/baselines-config.md`.
