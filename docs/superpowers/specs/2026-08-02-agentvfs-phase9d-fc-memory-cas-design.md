# AgentVFS Phase 9d: Firecracker Memory CAS — Raw-RAM Chunking + Native uffd Runtime COW

- Status: **landed 2026-08-02 — GATE9D_PASS 43/43** (3 consecutive runs + 1
  independent verification, all green; regression: gate9c 44/44, gate9b
  12/12, gate9a 12/12, `cargo test -p agentvfs` 222/222, clippy clean,
  Firecracker unit scopes green). Budgets frozen from warmup evidence
  before the counted runs; no miscalibrations.
- Date: 2026-08-02
- Parent: `docs/explore.md` Phase 9 (revision 4) and the Phase 9c spec
- Builds on: Phase 9a (mem.pack, manifests, split/join), Phase 9b (uffd-served
  restore), Phase 9c (the Firecracker virtio-fs device + DEVICE_STATE)

## Context

Gate 9c proved sandbox fork on Firecracker — but the memory half is not yet
CAS-shaped there: the snapshot is a full 512 MiB mem file plus vmstate, and
every restore **eagerly copies the whole mem file** into a fresh MAP_SHARED
memfd (`snapshot_file_shared`, stage 2). The 9a/9b memory machinery is
QEMU-specific: 9a parses the QEMU migration stream; 9b injects a uffd
registration into QEMU with ptrace because QEMU offers no external hook.

Firecracker is simpler on both axes, and this phase unifies the story:

- **The mem file is raw guest RAM** — a headerless concatenation of regions
  at cumulative offsets (`vm.rs:572-632`, `memory.rs:1070-1083`). No stream
  parser: chunk the file directly. Region layout comes from the vmstate's
  `vm_state.memory.regions` (`memory.rs:1015-1034`).
- **Firecracker natively restores memory over an external userfaultfd
  handler** (`MemBackendType::Uffd`, `persist.rs:591-623`) — the sanctioned
  hook 9b faked with ptrace injection on QEMU. Firecracker creates and
  registers the uffd itself, then hands the fd and a region list to the
  handler over a unix socket and never reads the socket again.

The goal: on Firecracker, children resume **lazily from the CAS image** —
the same "1× in the store + Σ(per-child touched)" claim 9b realized on
QEMU — and snapshots stop being monolithic full-RAM files.

## Verified facts (checked 2026-08-02 against the fork and vendored nydus)

- **Mem file format**: `file.set_len(mem_size)`; regions × slots written
  byte-for-byte in `GuestMemoryMmap.iter()` order; unplugged slots are
  seek-holes; **zero pages are physically written** in Full snapshots; Diff
  snapshots write only dirty pages (KVM dirty bitmap / mincore) and merge
  in place. Region i's file offset = Σ size(region j<i); the layout for
  restore lives in the vmstate, sanity-checked at load (exactly one plugged
  DRAM slot, `persist.rs:303-342`).
- **UFFD restore mechanics**: `PUT /snapshot/load` with
  `mem_backend.backend_type: "Uffd"`, `backend_path` = the handler's unix
  socket (`vmm_config/snapshot.rs:91-133`). `guest_memory_from_uffd`
  (`persist.rs:591-623`) creates regions, registers each with
  `MODE_MISSING`, then `send_uffd_handshake` (`persist.rs:648-699`): one
  message, a **bare JSON array** of `GuestRegionUffdMapping{base_host_virt_
  addr, size, offset, page_size, page_size_kib}` plus the **uffd fd via
  SCM_RIGHTS**. The protocol is one-way — Firecracker never reads the
  socket. Registration + handshake complete **before** device activation,
  so a handler is armed before any vring exists.
- **Today's blocker is one line**: `create_guest_memory` hardcodes
  `memory::anonymous` (`persist.rs:630`) — anonymous regions have no
  `file_offset`, so `update_mem_table` fails them
  (`devices/virtio/vhost_user.rs:429-434`). Stage 2's early rejection
  (`persist.rs:483-489`) just made that failure clean. Fresh-boot VMs with
  fs devices already use `memory::memfd_backed` (`resources.rs:500-536`) —
  exactly the shape `update_mem_table` consumes.
- **Kernel**: uffd missing-mode + `UFFDIO_COPY`/`UFFDIO_ZEROPAGE` on shared
  memfd (shmem) mappings — the same machinery 9b used on this gate host
  (`/dev/userfaultfd`, `vm.unprivileged_userfaultfd=0`).
- **nydus `block_uffd.rs` is Firecracker-wire-compatible** — its handshake
  special-cases the bare JSON array (`block_uffd.rs:647-666`) with the
  exact Firecracker field names, and its event loop, `UFFDIO_COPY`/
  `ZEROPAGE` wrappers and fault arithmetic (`:145-246, 284-358, 302-318`)
  are self-contained. Two mismatches, both recorded below: the bare-array
  default policy is `Zerocopy` (replies over the socket — which
  Firecracker never reads), and `UffdCore`'s data source is a RAFS
  `BlockDevice`, not the CAS store.

## The unregistered-mapper hazard (the phase's core correctness problem)

Shmem uffd delivery is **VMA-scoped** (9b's design journey, linux
`mm/shmem.c`): only a fault on a *registered* VMA reaches the handler.
Firecracker registers **its own** VMAs. The vhost-user fs backend maps the
same memfd through **its own, unregistered** VMA (`SET_MEM_TABLE`). Both
map the same inode; their fault semantics differ:

- **Backend write to a not-yet-populated page** (FUSE read completing into
  a guest buffer): instantiates a **zero page** in the memfd page cache and
  writes the payload into it. The guest's later fault finds the page
  present — no uffd event — and sees payload + **zeros where the snapshot
  had content**. If that page also held live pre-snapshot data (a malloc
  arena sharing the buffer's page), the data is destroyed.
- **Backend read of a not-yet-populated page** (FUSE write from a guest
  buffer filled **before** the snapshot and flushed **after** restore):
  maps the shared zero page without instantiating — the backend reads
  **zeros** and the guest's real data is silently replaced by zeros in the
  file.

Neither stock Firecracker nor 9b's QEMU form has an answer for this —
stock Firecracker's uffd path can't serve vhost-user devices at all
(anonymous memory), and 9b's gates never exercised backend-first-touch
ordering (its workloads complete all guest writes pre-snapshot). **The
hazard applies to 9b as shipped** — recorded here as an erratum; the same
fix applies and a Gate 9d arm ports back to QEMU as a 9b regression check.

**The fix — cooperative backend registration.** The handler owns the uffd;
registration is caller-local but only needs the fd. `memsnap serve` hands
its uffd fd to the **vendored nydusd** (out of band: an apisock verb or an
inherited fd — nydusd is ours), and nydusd registers its mem-table VMAs
with that uffd (marked vendored block in the virtiofs backend). Both
mappers' faults then funnel to the same CAS-serving handler; a page is
populated exactly once, from the image, regardless of who touches it
first. No QEMU/Firecracker changes; the same marked block serves both
VMMs.

## Design

### 1. `memsnap split --firecracker` (recording)

Input: the Firecracker mem file + the vmstate's `vm_state.memory.regions`.
Walk regions (layout from the vmstate; offsets arithmetic), chunk every
4 KiB page, dedup through the shared chunk index into `mem.pack` (zero
pages collapse to one chunk — Full files physically contain them),
`IndexMem` envelopes ride `meta.log`. Manifest: region layout +
plugged-slot bitmap + page→chunk hashes + the **vmstate bytes verbatim**
(it embeds the DEVICE_STATE blob — the memory↔filesystem pairing stays
structural, as in Phase 6/9a) + the paired FS root. The parser is new but
trivial next to 9a's QEMU stream parser: ranges, not sections.

### 2. `memsnap join --firecracker` (eager baseline)

Regenerate a mem file from manifest + chunks for stock `File`-backend
restore. Keeps parity with today's restore path and is the warm fallback
when no handler is wanted.

### 3. `memsnap serve --firecracker` (runtime COW)

An external uffd handler process: accept Firecracker's handshake (bare
JSON array + fd), then serve faults from the CAS image (manifest slot →
chunk → `UFFDIO_COPY`; zero slots → `UFFDIO_ZEROPAGE`). Implementation:
lift the self-contained event loop + uffd-io pieces from the vendored
`block_uffd.rs` into the agentvfs crate with a CAS chunk source — do **not**
wire RAFS `BlockDevice` in, and do not reuse the socket-reply `Zerocopy`
policy (Firecracker never reads the socket; a zerocopy reply would hang
the guest on its first fault — the recorded mismatch). Also implements
the cooperative-registration half: hand the uffd fd to nydusd.

### 4. Vendored nydusd change (marked block)

Register the mem-table VMAs with the handler-provided uffd fd after
`SET_MEM_TABLE`. Small, VMM-agnostic; fixes the hazard on Firecracker
**and** on QEMU/9b.

### 5. Firecracker fork change (stage 3)

Lift the stage-2 `MemBackendType::Uffd` rejection (`persist.rs:483-489`):
thread `has_fs_devices` (`persist.rs:419-426`) into `create_guest_memory`
and select `memory::memfd_backed` instead of `memory::anonymous` when fs
devices are present. ~20 lines. Registration and handshake are unchanged
(uffd-on-shmem works on the memfd VMAs); `update_mem_table` then gets
fds + cumulative offsets exactly as in the fresh-boot path. Verify:
balloon `EVENT_REMOVE` interplay on shared memory, and the
shared-mapping fault-cost note (`resources.rs:514-517`).

### What stays as-is

The fs device, DEVICE_STATE save/load (orthogonal to the memory backend —
the blob rides the vmstate either way), the AgentVFS crate's filesystem
semantics, and the QEMU gates. Cross-host fetch (9.5/9.7) composes
unchanged: the mem.pack format and export artifacts are VMM-agnostic;
only the manifest's tail differs.

## Gate 9d

`scripts/gate9d-fc-memcow.sh`, 3 consecutive runs + 1 independent
verification, budgets frozen before the first counted run.

- **D1 — split/dedup.** A 512 MiB Firecracker snapshot splits into
  mem.pack with zero-collapse; growth vs the raw mem file reported
  against 9a's M1/M2 anchors (split time budget set with the anchors
  before the run).
- **D2 — join parity.** A regenerated mem file restores a working guest
  (eager path) with Gate 9c's C1 check set.
- **D3 — lazy restore (runtime COW).** A child restores with
  `MemBackendType::Uffd` + `memsnap serve --firecracker`: pages served on
  demand only (bytes-served ≈ touched set, 9b's light/heavy anchors);
  resume-to-first-useful-work measured against Gate 9c's 274–333 ms
  eager anchors (budget frozen before the run).
- **D4 — the hazard arm (the designed regression test).** Guest fills a
  write buffer with a pattern **pre-snapshot** and its first post-restore
  action is the `pwrite` that references it; plus a FUSE read into a
  buffer sharing a page with live pre-snapshot heap. Without cooperative
  registration the file/heap come back zero-corrupted; with it, exact.
  Then the same arm against QEMU/9b as the erratum's regression check.
- **D5 — fork parity.** Gate 9c's C4 with lazy restore: memory↔filesystem
  consistency on all instances, branch isolation, child-failure
  isolation, and physical bytes.
- **Regression:** Gate 9c unmodified (44 checks), gate9b 12/12, gate9a
  12/12, `cargo test -p agentvfs`, clippy, Firecracker unit tests.

## Risks / open questions

- **Backend-side uffd registration privilege**: `UFFDIO_REGISTER` with a
  handler-provided fd from the nydusd process — expected to need no
  privilege beyond the fd (the 9b `/dev/userfaultfd` path applies);
  verified in the gate environment.
- **Shared-fault cost**: the memfd/MAP_SHARED fault path is pricier
  (resources.rs:514-517) and every first touch now also pays a uffd
  round trip; the D3 numbers decide whether lazy beats eager at this RAM
  size (9b's answer on QEMU: yes for fork fan-out).
- **Diff snapshots**: holes read as zero and dedup naturally, but the
  split must treat a Diff-merged file's provenance as opaque — recorded,
  not special-cased.
- **Firecracker upstream shape**: the stage-3 lift is small and arguably
  upstreamable (it fixes uffd restore for *all* vhost-user devices);
  the cooperative nydusd registration is ours to carry.

## Implementation notes

**Split/join (sections 1–2)** landed first (uncommitted working tree):
`src/agentvfs/src/memsnap_fc.rs` + `src/agentvfs/tests/memsnap_fc.rs` and
the `memsnap split/join --firecracker` CLI arms.

**Serve + cooperative registration (sections 3–4), landed 2026-08-02,
uncommitted working trees.**

- `memsnap serve --firecracker` lives in `src/agentvfs/src/memserve_fc.rs`
  (new module; CLI arm in `src/agentvfs/src/bin/memsnap.rs`):
  `--manifest <hex> --store <dir> --sock <uds> --backend-sock <uds>
  [--count N|--once]`. One poll loop over both uffds; the handshake is
  the Firecracker bare JSON array + SCM_RIGHTS for BOTH peers (recv/send
  lifted from the vendored `block_uffd.rs` without the sendfd dependency;
  the Zerocopy policy was NOT lifted — Firecracker never reads the
  socket). The nydusd handoff deliberately reuses the Firecracker
  descriptor shape, so there is one parse path (`parse_regions`).
  Design deviation from section 3/4's "handler hands its uffd fd to
  nydusd": registration is caller-local, so the final shape is inverted —
  nydusd creates its OWN uffd via /dev/userfaultfd, registers its
  mem-table VMAs, and hands THAT fd + descriptors to the serve (the brief
  for the landing corrected the spec text; functionally identical: both
  mappers' faults funnel to the same CAS-serving handler).
- The vendored nydusd marked block is in `nydusd/src/virtiofs.rs`
  (`update_memory`, i.e. inside SET_MEM_TABLE — before
  SET_VRING_ENABLE(1)): env key `AGENTVFS_MEMSERVE_SOCK`; absent → fully
  inert (Gate 9c re-run 13/13); set → connect, create uffd, UFFDIO_API,
  register every mem-table VMA (missing mode; COPY+ZEROPAGE verified per
  range), send fd + descriptors in one sendmsg; any failure → daemon
  exits(1) loudly. Sync checker green; README inventory updated.
- Unit tests: `src/agentvfs/tests/memserve_fc.rs` (10: handshake parse
  both shapes + rejections, socket round-trip, pre-handshake EOF,
  slot/zero-vs-copy resolution, wrong-version rejection, fd-loss stream
  semantics, a hermetic two-uffd/one-memfd end-to-end incl. a
  backend-first write, `--count` bound) and the nydusd inert-by-default
  test in the marked block. `cargo test -p agentvfs` 222/222,
  clippy `--workspace --locked -- -D warnings` green (2 known vendored
  warnings).
- Spike: `scripts/spike/gate9d-serve-smoke.sh` (OUT=/tmp/p9d-serve) —
  12/12 PASS first run: 512 MiB mem file split to a 94.5 MB mem.pack;
  lazy child served **4,162 pages / 17,047,552 B** total (firecracker
  stream 4,160 + backend stream 2 — the backend faults are FUSE-response
  DMA into not-yet-populated guest pages, i.e. the hazard path engaged
  and served correctly); child's RAM-pattern sha256 == parent's;
  post-restore write reached the store; clean reboot.
- D4 note for the gate harness: the unset-`AGENTVFS_MEMSERVE_SOCK` arm
  needs the spec's deterministic guest workload (pre-snapshot dirty FUSE
  write flushed post-restore; FUSE read into a buffer page-sharing live
  heap) — the smoke's workload proves engagement, not detection.

**Gate 9d (PASSED 2026-08-02, 43/43 — 3 consecutive runs + 1 independent
verification):** `scripts/gate9d-fc-memcow.sh` (the `hazard_probe` static
helper is embedded as a heredoc; ~4–6 min per run; transcripts
`/tmp/p9d-gate-run{1,2,3,verify}.log`). Budgets frozen in the header from
warmup evidence before the counted runs; no miscalibrations. D1 split
832–886 ms, growth ~95.9 MB vs 536.9 MB raw; D3 resume medians 157–176 ms
(beats Gate 9c's eager 274–333 — no 512 MiB copy per child), ~16.8 MB
served per child; D5 fork 3183–3224 ms (the window now carries the
~840 ms split + 4 serve/daemon starts ~1.25 s — honestly slower than
Gate 9c's eager 1438–1585 ms, which paid the per-child copy instead),
per-child resume ≤254 ms, fs bytes 952–962 KB vs 3.52–3.55 MB
independent plus ~94.4 MB one-time mem.pack growth. **The D4 verdict
refines the spec's hazard framing with evidence:** the deterministic
probe (O_DIRECT — required, since the AgentVfs layer offers no
DIRECT_IO and buffered I/O never pins user pages for backend DMA)
showed the hazard's PRIMARY Firecracker manifestation is not content
corruption but **total fs-device death**: the backend's restore-time
ring access zero-instantiates the avail-ring page (an unregistered
shmem read fault *allocates* a zero folio on this path — linux
`mm/shmem.c`), destroying the snapshot's `used_event` so the guest
never kicks again (vCPU in `handle_userfault`, guest in
`request_wait_answer`). On QEMU (stock 9b) the guest's ring touch IS
served by the injected registration, so the device survives and the
predicted content corruption appears — **the 9b erratum is confirmed,
not hypothetical**: pre-snapshot write buffer read back as zeros
(`D4A_FILE_CORRUPT`), live-heap canary zeroed, writeback page zeroed.
With the marked block set, both VMMs are exact on every run. Failure-arm
nuance recorded: `PUT /snapshot/load` returns HTTP 204 with a dead
backend socket (vhost-user `SET_MEM_TABLE` carries no reply-ack) — the
load "succeeds" and the fs device is functionally dead; the F1 check
asserts the daemon's loud activation failure + stalled guest I/O + no
VMM panic. Regression: gate9c 44/44, gate9b 12/12, gate9a 12/12,
`cargo test -p agentvfs` 222/222, clippy clean, FC unit scopes green
(the 5 tap-EPERM persist failures are the named environmental set).
