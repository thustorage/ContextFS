# AgentVFS p73: fs-arm op-count levers B + C — compound RO open and vring adaptive polling

- Status: **LANDED, default-ON (2026-08-29)** — B1 verdict: A/B 3+3 + 2
  controls green, engagement 7,104–7,236 compound_ro/cell (≈ the sized
  7,014), declines 0, ops −19.5% median, wall −8.5% median (the −≥8% bar
  met at n=3); the same-day owner call flipped the knob default-on
  (`=0` opts out) and defaulted the fs-arm kernel to vmlinuz-compound
  (zero-env certification PASS, `out/p73-zeroenv`). C verdict: serve −23%,
  wall −5.6% median, opt-in (`AGENTVFS_VRING_POLL_US`). Full record:
  baselines-config §4bf. As-built deltas from the design text below: (1)
  the reply carries `fuse_open_out + content_size` (no fuse_entry_out —
  lookup stays put) and a per-file decline is an EMPTY reply (content_size
  0, exact-fill-only on the guest side); (2) three probe-pinned fixes the
  design didn't foresee — the crate's `FileSystem for Arc<FS>` blanket impl
  delegates explicitly and needed the new method (else trait-default ENOSYS
  past the Vfs), the guest's `fuse_simple_request` with out_argvar returns
  the PAYLOAD LENGTH (treat ≥0 as success, verify payload == content_size
  == i_size), and `filemap_add_folio` returns the folio LOCKED (fill →
  mark → unlock); (3) the guest's SEEK_DATA/HOLE on a compound fh-0 handle
  takes a local fallback in fuse_lseek (the daemon never sees it).
- Sizing premises (p72 census-detail, baselines-config §4be — measured, n=2 tight, fsdig8 linear):
  - RO write-free chains ≤128 KiB: **7,014/cell, mean 1.1 reads → ≈14.4% of all ops** (lookup+open+read+flush+release per small file — the python import-machinery shape). B's target.
  - Per-op transport (vring kick/exit/wake + guest-kernel path length) is ~half the residual; the kick/wake share within it is UNSIZED — C sizes it by building the lever behind a knob and A/B-ing (the spike is the measurement, per house rule).
  - Dead by measurement (do not re-open): walk fusion ≤3.9%; NOFLUSH under writeback (§4be); multi-queue (§4h).

## B1 — FUSE_COMPOUND_RO (guest kernel patch + daemon opcode)

One round trip replacing `OPEN + READ×n (+ the handle's FLUSH/RELEASE)` for
small read-only regular files. LOOKUP stays as-is (the dentry walk is
already cached/negative-dentry-optimized; fusing the *open+read* chain is
the win).

### Guest patch (`benchmarks/agent-state/kernel-dax/`, on the 6.17.13 tree)

- New opcode `FUSE_COMPOUND_RO` (vendor number beyond upstream's max; both
  ends are ours). Request: `{nodeid, flags}` (as FUSE_OPEN). Reply:
  `{fuse_entry_out, fuse_open_out, size}` followed by the file content —
  written by the daemon DIRECTLY into guest page-cache pages (the virtio-fs
  reply-into-guest-buffer shape, exactly as READ): zero-copy, and mmap of
  the file works because the pages are real page-cache pages.
- Interception point: `fuse_open()`/`fuse_do_open` (fs/fuse/file.c). Gate:
  `fc` negotiated the compound bit AND `O_RDONLY` (no O_CREAT/O_TRUNC) AND
  `0 < i_size_read(inode) ≤ COMPOUND_RO_CAP` (128 KiB — the p72 mode). On
  success: the reply's pages are added to the inode mapping uptodate (the
  fuse_readpages_fill flow), `ff->open_flags |= FOPEN_NOFLUSH`-equivalent
  state so close sends neither FLUSH nor RELEASE (the no_open path shape —
  `ff->args == NULL`), reads/mmaps serve from the page cache.
- Decline ladder, every step fail-safe to the stock path: stock daemon →
  ENOSYS → the guest marks the mount no-compound permanently; per-file
  decline (daemon answers `COMPOUND_RO_DECLINED`: non-regular, oversized,
  scratch/DAX-marked, RB-pack synthetic) → the guest issues the standard
  OPEN; guest without the patch never sends the opcode at all.
- Coherence: identical envelope to open+read today (AUTO_INVAL_DATA open
  invalidation applies to the populated pages; the 1 s entry/attr timeouts
  bound staleness; the daemon serves content current at reply time — the
  existing read-coherence class, no new window). Mutation during a
  compound = the same race class as a read racing a write.

### Negotiation — INIT flags2 vendor bit

The INIT_EXT/flags2 mechanism already carries PERFILE_DAX (bit 33, the
Phase-13 precedent): add `FUSE_AGENTVFS_COMPOUND_RO` as a flags2 vendor
bit (bit 40) in the vendored crate's FsOptions, advertised by AgentVfs's
`init()` (daemon knob `AGENTVFS_COMPOUND_RO`, default ON post-A/B), masked
by the kernel's offer. The guest patch checks the negotiated connection
flag; stock kernels drop unknown out-bits silently.

### Daemon side

`AgentVfs::compound_ro(inode) -> io::Result<CompoundReply>`: resolve the
node (ESTALE/deleted → decline), regular-file check, size ≤ cap, content
from the same read path `read()` uses (overlay stage shadow → base blob →
fallback_blob) — no handle, no pin, no staged-write interaction. One new
opcode arm in the vendored server's dispatch. Census op counter `CompoundRo`
+ a decline-reason stage gauge set (the A/B engagement proof).

### Bars (pre-registered)

- Engagement: on-arm `compound_ro` ops ≈ 7k/cell-class; open+read+flush on
  RO small files drop by the same class; tight ×3.
- Perf: pytest step wall −≥8% median on 3+3 interleaved (the 14.4% op cut
  × transport+guest share; bar set below the op share deliberately).
- Correctness: dig oracles (content hashes) green; new unit tests (decline
  ladder ×3, size cap, mutation-during-compound, mmap of a compounded
  file); the stock-kernel and stock-daemon fallback cells green.

### Risks

- Guest kernel patch maintenance grows (third patch on the tree after
  async-removemapping + REDIRECT_DIR config). Mitigation: self-contained
  file.c patch, fail-safe ladder.
- Reply payload up to 128 KiB+headers per op — the vring max request size
  covers it (BIG_WRITES/MAX_PAGES negotiated: 1 MiB).
- Decline-on-oversized costs one wasted round trip — capped by the
  guest-side i_size gate, so statistically rare (chain sizing says the
  class is ≤128 KiB).

## C — vring adaptive polling (daemon-side, no guest change)

Today `process_kick` (nydusd virtiofs.rs) sleeps on the kick eventfd
between bursts; the per-op wake latency rides every request. Spike shape:
after the EVENT_IDX drain loop reports empty, spin-poll the avail ring for
up to `AGENTVFS_VRING_POLL_US` (default 0 = off; knob in µs) before
returning to sleep — the classic adaptive-polling trade (a slice of one
host core vs per-op wake latency). Fail-safe: poll budget 0 reproduces the
stock behavior bit-for-bit.

Bars: sizing IS the verdict — measure kick counts/serve-wake latency delta
(census stage timers on the poll loop) and the step-wall A/B; kill if the
wall delta stays inside §4f noise at a non-trivial host CPU cost (recorded
as the spinning core's busy ns per step).

## Non-goals

- No block-arm changes. No writeback-cache contract change (§4be's pending
  owner decision is independent). No guest-visible semantic change beyond
  the opcode (content bytes identical; the dig oracles assert it).

## Test plan

- Unit: compound handler (serve/decline/size-cap/mutation race), the
  dispatch arm, pin/ref accounting absence (no handle allocated).
- Spike: `scripts/spike/p73-vring-poll-ab.sh` (C, first — cheap) and
  `scripts/spike/p73-compound-ab.sh` (B1: engagement + walls + oracles,
  stock-kernel and stock-daemon control cells).
- Gate: `cargo test -p agentvfs`; gate13/21 unchanged (DAX paths
  untouched); the dig's own oracles are the guest-side proof.
