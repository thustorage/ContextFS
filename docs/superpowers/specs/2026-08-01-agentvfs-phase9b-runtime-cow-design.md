# AgentVFS Phase 9b: UFFD-Served Memory Restore — Runtime COW via Injected Registration

- Status: **landed 2026-08-01 — GATE9B_PASS 12/12** (B1–B5 budgets green;
  regression suite green: gate9a unmodified 12/12, gate6 8/8,
  `cargo test -p agentvfs` 200/200, clippy clean). Revised 2026-08-01
  after gate runs 1–2 (the first form — a userspace QEMU *postcopy*
  source — failed two gate findings, recorded openly in the design
  journey; the ptrace-injection form below replaced it). Budgets were
  frozen before the first gate run of the landed form.
- Date: 2026-08-01
- Parent: `docs/explore.md` "Phase 9b — Optional: UFFD-Served Memory
  Restore (runtime COW)"
- Builds on: Phase 9a spec (mem.pack, manifests, split/join), Phase 6
  spec (sandbox fork)

## Context

Phase 9a made memory snapshots content-addressed; Phase 9.5 made them
transportable. What remains is the run side: today every child restores to
**full private RAM** — join regenerates the entire image and stock
`-incoming file:` materializes every non-zero page before the guest
resumes. Phase 9b is the runtime half: **children resume from the CAS
image and materialize only the pages they touch**, copying up on first
touch into the child's private memfd. The snapshot's pages live once (in
the store); N children cost Σ(per-child touched) host RAM, not N× full.

### Design journey (recorded openly; each step has evidence)

1. **True cross-child clean-page sharing** (1× resident + Σ dirty) is
   architecturally impossible with vhost-user + stock QEMU: vhost-user
   forces `share=on`; `MAP_PRIVATE` COW-breaks pages into anonymous
   memory the daemon's shared mapping can't see (explore.md); KSM does
   not scan memfd/shmem (the user's catch, explore.md).
2. **External uffd monitor on its own mapping of the child memfd** —
   dead. shmem missing-fault delivery is **VMA-scoped**, not
   inode-scoped: `shmem_get_folio` checks `userfaultfd_missing(vma)` on
   the *faulting* VMA (linux mm/shmem.c:2488). Only a registration on
   QEMU's own RAM VMA sees the guest's faults.
3. **One paused source QEMU serving N postcopy migrations** — dead:
   `RUN_STATE_POSTMIGRATE` refuses a second `migrate`
   (migration/migration.c:1897-1901), and stock postcopy
   background-streams all pages anyway (ram.c:2300-2314). Worse than 9a.
4. **Userspace postcopy *source* + stock postcopy *destination***
   (the first gate form) — dead on two gate findings:
   - **Run 1**: QEMU's destination vetoes postcopy unless the vhost-user
     backend negotiated `VHOST_USER_PROTOCOL_F_PAGEFAULT`
     (`vhost_user_postcopy_notifier` POSTCOPY_NOTIFY_PROBE,
     vhost-user.c:2095-2103). A marked local change (the project's
     established mechanism) advertised it; the crate's `postcopy` feature
     supplies the advise/listen/end handlers.
   - **Run 2**: with PAGEFAULT negotiated, QEMU's postcopy mem-table
     path (`vhost_user_set_mem_table_postcopy`, vhost-user.c:890) sends
     `SET_MEM_TABLE` at `cont` and **unconditionally waits for a full
     echo reply** carrying the backend's mapping addresses ("postcopy
     client bases"). rust-vmm vhost 0.15.0 / vhost-user-backend 0.21.0 —
     whose `postcopy` feature was built for Cloud Hypervisor's flow —
     never send it (still absent in 0.16/0.17). Deadlock: QEMU waits for
     the echo, the daemon waits for the next message. Root-caused with
     strace + tracepoints; the backend-fault half (advise uffd + QEMU's
     shared-fault waker) demonstrably worked (7 pages served through
     `vhost_user_postcopy_waker` before the wedge). QEMU requires the
     advise fd (`qemu_chr_fe_get_msgfd` errors without it), so there is
     no fd-less variant; implementing the echo means patching both
     rust-vmm crates (a trait extension so the dispatcher learns the
     mapping addresses) — recorded as considered-and-rejected alternative
     **B** (new vendoring class, upstream-shaped work). Alternative **C**
     (a vhost-user shim playing the backend's postcopy side with its own
     uffd and self-consistent bases) was recorded as considered-and-
     rejected (a permanent new component in the control path).
5. **Landed: ptrace-injected uffd registration (design A).** The child
   boots from a **page-less** `-incoming file:` stream (prefix + ram
   geometry + device tail — a complete valid precopy stream with zero
   page records) with `-S`. A host tool — `memsnap serve`, running as the
   child QEMU's **parent** (fork+exec, so Yama scope=1 permits ptrace) —
   injects `userfaultfd` creation + `UFFDIO_API` + `UFFDIO_REGISTER`
   (MISSING) into the stopped child's own RAM VMA (CRIU compel-style
   syscall injection), reads the uffd fd back through `/proc/<pid>/fd`,
   and serves every subsequent fault straight from the CAS image
   (manifest slot → chunk → `UFFDIO_COPY`; zero slots →
   `UFFDIO_ZEROPAGE`). No QEMU changes, no daemon changes, no vendored
   changes, no crates.io patching, no migration-protocol conformance
   burden — the fence from 9a/9.5 holds. KVM async page faults make
   guest stalls transparent (kernel docs, QEMU/KVM section).

This is the overlaybd-style userspace memory layering recorded in
explore.md: the lower layer is the CAS image, the upper layer is the
child's private memfd, and the layering engine is a userspace process —
here with the registration injected rather than offered by the VMM.
Capture stays the 9a frozen path (`stop → migrate file: → cont`); the
"runtime" is restore-and-run.

## Verified facts (checked 2026-08-01)

- **Kernel** (gate host 6.17): shmem/memfd uffd missing faults +
  `UFFDIO_COPY`/`UFFDIO_ZEROPAGE` complete since 5.11–5.14; delivery is
  VMA-scoped (mm/shmem.c:2488) — the reason for injection. KVM async
  page faults compose with uffd (kernel.org userfaultfd admin guide).
- **uffd privilege**: `vm.unprivileged_userfaultfd=0` on the gate host;
  `/dev/userfaultfd` is the access path the gate uses (chmod 0666,
  user-sanctioned 2026-08-01, restored on request). The injected
  `USERFAULTFD_IOC_NEW` honors the node permissions (no CAP_SYS_PTRACE
  needed for kernel-fault mode), unlike the bare syscall.
- **Yama `ptrace_scope=1`**: a process may ptrace its direct children.
  `memsnap serve` therefore spawns the child QEMU itself (fork+exec) and
  is its parent. The injection uses `PTRACE_SEIZE`/`PTRACE_INTERRUPT`/
  `PTRACE_SYSCALL`/`PTRACE_SINGLESTEP`/`PTRACE_{GET,SET}{REGS,DATA}` —
  no code poking: at a syscall-exit stop, RIP−2 is a `syscall`
  instruction; setting registers and single-stepping executes one
  arbitrary syscall per step (the compel technique).
- **QEMU 8.2.2 restore path** (9a facts stand): `-incoming file: -S`
  loads RAM page records before device sections; a ram section with
  MEM_SIZE geometry and **zero page records** is valid (pages are
  optional records); the destination's fresh memfd starts zero-filled
  (9a risk 4). The config/section/tail framing is unchanged, so
  `memsnap join` with page emission skipped yields a complete,
  stock-consumable stream.
- **Machine init writes pc.ram**: with `-kernel`/`-initrd`, QEMU writes
  the kernel, initrd, cmdline, and linuxboot option ROM into pc.ram
  during machine init — before any registration can exist. Those pages
  are *present* and will never fault; they must be clawed back (the
  snapshot is authoritative for every pc.ram page). Mechanism: the serve
  process maps the same memfd via `/proc/<pid>/fd`, `mincore()` to find
  present pages, and overwrites any whose content differs from the
  manifest's chunk (present pages never fault — the serve process's own
  mapping is not registered). After the fixup, present pages are correct
  and missing pages fault to the serve process.
- **No prealloc**: `memory-backend-memfd` defaults to `prealloc=off` —
  QEMU does not touch the RAMBlock pages at allocation (recorded; the
  gate's RSS checks would catch a violation as a blown budget).
- **Postcopy findings** (the abandoned form): recorded in design
  journey 4 with file:line evidence.
- **Daemon visibility**: the daemon maps the child's memfd MAP_SHARED
  and is not uffd-registered (its VMA is not QEMU's). If it touches a
  not-yet-served page first, the kernel zero-populates it (risk 4) —
  bounded to device-scratch pages, benign by virtio buffer semantics.

## Design

### Components

1. **`memsnap join --light <manifest-hex> <store> <out-stream>`** — the
   page-less stream: `join_stream` with the page-record END section
   omitted (prefix verbatim, ram START with MEM_SIZE + block list + EOS
   + footer, then the verbatim tail incl. the `0x00` EOF byte). Size is
   the device tail (~1–5 MB at gate scale), not the image.
2. **`memsnap serve <manifest-hex> <store> --qmp <sock> --ready <file>
   -- <qemu argv…>`** — the layering engine, one per child:
   - fork+exec the child QEMU (serve is its parent);
   - poll the child's QMP socket until `query-migrate` reports
     `completed` (the page-less load finished; machine init long done);
   - discover the child's pc.ram VMA(s) in `/proc/<pid>/maps` (name
     `memfd:pc.ram`), open the memfd via `/proc/<pid>/fd`;
   - inject: seize the child's main thread, run to a syscall-exit stop,
     single-step `open("/dev/userfaultfd", O_RDWR|O_CLOEXEC)`,
     `ioctl(USERFAULTFD_IOC_NEW, O_NONBLOCK)`, `ioctl(UFFDIO_API)`,
     `ioctl(UFFDIO_REGISTER {range: each pc.ram VMA, mode: MISSING})`
     (scratch structs written to the child's stack; API features read
     back and validated — missing SHMEM support = fail loud);
   - read the uffd fd number back, open it via `/proc/<pid>/fd`;
   - clawback: `mincore()` the memfd, overwrite every present page that
     differs from its manifest chunk (or zero slot);
   - write the ready file, then serve: `read` uffd events;
     `UFFD_EVENT_PAGEFAULT` → slot = (addr − VMA start + VMA file
     offset) >> 12 → `UFFDIO_COPY` the chunk's page bytes (or
     `UFFDIO_ZEROPAGE` for the zero chunk) through the `/proc`-opened
     uffd fd — ioctls act on the child's registered VMA (the documented
     non-cooperative manager model);
   - missing/corrupt chunk → log + SIGKILL the child + exit 1 (never
     fabricate page content — spec risk 5);
   - child exit → uffd EOF → log final counters + exit 0.
3. **The store** stays read-only for serving; N children = N serve
   processes from one immutable manifest.

### What 9b buys

- **Children materialize only touched pages** (served-bytes + RSS
  budgets B3/B4).
- **No full image anywhere**: the store holds the 1×; a child's memfd
  holds its touched set; the serve process holds nothing.
- **N concurrent children from one immutable manifest** — no source-side
  state machine at all.
- **Stock everything**: QEMU 8.2.2, daemon, vendored tree, crates.io
  pins — all unmodified (the run-1 PAGEFAULT change was reverted).
- **Re-capture composes** (recorded, not gated): a later `migrate
  file:` reads RAM through QEMU's registered VMA; missing pages fault
  and are served — correct content, one fault per untouched page.
- **The layering point**: chunk resolution is one function; a future
  cross-host arm swaps the local read for a 9.5 RangeSource fetch
  (recorded, not gated).

### What 9b does NOT buy

- **No physical clean-page sharing across children** — impossible with
  vhost-user + stock QEMU (journey 1–2). Dedup is against the store.
- **No bulk-transfer win**: one fault round trip per 4 KiB page.
- **Device-scratch pages may differ from the snapshot** (risk 4).

### What 9b is NOT (scope fence)

- No QEMU, daemon, vendored-code, or crates.io changes (the run-1/2
  learnings are recorded, not shipped). No migration-protocol work.
- No background streaming, no prefetch (open question 1).
- No cross-host arm (9.5 composition recorded, not gated).
- No changes to capture (9a), the FS half, manifest format, or
  `memsnap join`'s full-restore path (gate9a stays green unmodified).
- No memory-aware GC (unchanged from 9a's recorded state).

## Budgets (frozen 2026-08-01, before the first gate run of this form)

Anchors (gate 9a run of record): split 487–550 ms; per-child
QEMU-start→G9_VERIFY_OK 164–197 ms on the full-restore path; parent
stream ~170 MB; marker 64 MiB = 16,384 pages.

- **B1 (child start)**: serve-spawn → ready-file ≤ 4000 ms per child
  (fork+exec, machine init, page-less load, inject, clawback).
- **B2 (resume latency)**: QMP `cont` → G9_VERIFY_OK (heavy child c1:
  full 64 MiB marker sha256 + gate6 check set through page faults) ≤
  5000 ms; `cont` → G9B_LIGHT_OK (light child c2: touches ≤ 8 MiB) ≤
  3000 ms.
- **B3 (transfer economy / laziness)**: bytes served to c2 at quiesce
  ≤ 32 MiB — against ~170 MB for the full image. Bytes served to c1
  ≥ 64 MiB (the marker provably flowed through the fault path) and
  ≤ 300 MiB.
- **B4 (RAM economy)**: c2's pc.ram VMA Rss (smaps, at quiesce) ≤
  64 MiB — a full materialization is ≥ ~150 MB (9a's non-zero set).
  c1's Rss ≥ 64 MiB (marker resident) and ≤ 256 MiB.
- **B5 (isolation / store immutability)**: after c1 dirties 32 MiB of
  guest RAM post-verify, c2's 1 MiB marker-prefix sha256 still equals
  the parent's pre-fork value; the manifest still decodes and mem.pack
  is byte-identical (serve is read-only).

## Gate plan

`scripts/gate9b-runcow.sh`, cloning gate9-memsnap.sh's harness with
these deltas:

1. Parent: identical to gate9a (64 MiB RAM marker, full + 1 MiB-prefix
   sha256 recorded pre-fork; cooperative boundary capture; split).
2. **uffd privilege precheck**: writable `/dev/userfaultfd` or abort
   loud with setup instructions (the user chmod'd 0666 for this phase;
   recorded in verified facts).
3. Children c1 (heavy) / c2 (light): the gate regenerates the page-less
   stream (`memsnap join --light`), then starts each child THROUGH
   `memsnap serve … -- <qemu argv>` (identical machine config incl.
   `-kernel`, with `-incoming file:<light> -S`). B1 timed to the ready
   file; QMP `cont`; GO line; B2 timed.
4. c1 runs gate9a's heavy path (verify + 64 MiB marker + workload +
   32 MiB dirty); c2 runs the light path (verify + 1 MiB prefix +
   tiny workload).
5. Quiesce, then: served-byte counters from serve logs (B3); pc.ram VMA
   Rss from `/proc/<pid>/smaps` (B4); c2 prefix-sha equality + mem.pack
   identity + `memsnap join` still succeeds (B5).
6. Serve-failure arm: kill -9 c2's serve, release c2's GO2 (touches
   brand-new pages) — the guest must stall with NO fabricated content
   (no G9B_LATE_DONE; vCPU blocked on the dead uffd queue).
7. Regression: gate9a unmodified (the full-restore fallback) and gate6
   once.

Unit/integration coverage in `cargo test -p agentvfs` (no QEMU):
page-less join round-trips through the 9a splitter (manifest identity
with the zero-heavy expectation); maps/VMA parsing; clawback logic
(present-differing pages overwritten, zero slots zeroed, missing pages
untouched); the uffd serve loop against an in-process memfd (register
on our own VMA — the same code path as injected, minus ptrace: read
faults served from the fixture store, zero slots ZEROPAGE'd, missing
chunk → loud); **the injection path against a spawned child process**
(fork a child mapping a memfd, inject registration, drive faults in the
child, assert served content — the hermetic proof of the compel
mechanics).

Checks (GATE9B_PASS/FAIL each + summary):

1. parent_snapshot (as gate9a)
2. uffd_prereq (probe outcome)
3. children_start (B1, both children ready)
4. heavy_child_resume (B2 c1 + marker sha equality)
5. light_child_resume (B2 c2)
6. fork_fs_memory_consistency (parent + c1 + c2, as gate6/gate9a)
7. transfer_economy (B3)
8. ram_economy (B4)
9. isolation (B5)
10. parent_unaffected (parent post-capture verify + marker + workload)
11. serve_failure_loud (kill serve → guest stalls, never fabricates)
12. leftover_processes none

## Risks

1. **Injection fragility** — the compel mechanics are pinned by a
   hermetic test (spawned child, real ptrace, real uffd) and fail loud
   (any seize/step/ioctl error aborts the serve before the ready file;
   the gate never conts). Kernel-version sensitivity is low (ptrace and
   uffd ABIs are stable; the API-features handshake is validated).
2. **uffd privilege (environment prerequisite)** — the injected
   `USERFAULTFD_IOC_NEW` needs `/dev/userfaultfd` access (or
   CAP_SYS_PTRACE, or `unprivileged_userfaultfd=1`). The gate checks and
   aborts with instructions; the 0666 node mode for this phase was
   user-sanctioned and is restorable (`chmod 0600`).
3. **Machine-init page clawback** — pinned by unit tests and by B6-style
   content proof (the marker's 16,384 pages sha256-match in every
   child); a missed present page would be caught as a sha mismatch,
   never silently.
4. **Daemon shared-mapping fault hazard (analyzed, bounded)** — the
   daemon's VMA is not uffd-registered; a daemon-first touch of a
   not-yet-served page zero-populates it permanently. Only device-
   scratch pages are daemon-first (used ring, read-reply buffers the
   device writes); descriptor/avail-ring pages are guest-written first
   and served normally; scratch pre-content is undefined to the guest by
   virtio buffer semantics. Guest-touched pages are always served
   correctly (the marker sha256 proves 16,384 of them per child). The
   full fix is alternative B (recorded, rejected: crate patches).
5. **Serve death mid-child** — the child's next cold fault blocks its
   vCPU on the dead uffd queue: an operational stall, never fabricated
   content (QEMU never synthesizes pages; the serve never writes zeros
   except manifest zero slots). Gate check 11 proves the semantics.
6. **RSS measurement methodology** — Rss from the child's
   `/proc/<pid>/smaps` scoped to the `memfd:pc.ram` VMA at quiesce;
   serve-side mem.pack reads are host page cache, not child RSS (B3/B4
   deliberately measure different things).
7. **Serve lifetime rule** — the serve process must outlive its child:
   an early exit leaves missing pages unfaultable (risk 5's stall).
   The gate kills serves only with their children; a future re-capture
   (`migrate file:`) of a lazy child requires its serve alive (recorded,
   not gated).

## Open questions

1. Prefetch/read-ahead around faults (safe: duplicates are idempotent
   page writes; the destination dedupes by presence). B2's headroom
   decides.
2. One serve process, N children (ptrace-permission structure allows
   it: it would be parent of all) vs N processes (gate choice).
3. Alternative B as upstream work (rust-vmm echo implementation) —
   would retire risk 4 properly.
4. Cross-host serve: chunk reads behind a 9.5 RangeSource (fetch on
   fault through the Dragonfly fabric). Not gated here.
5. `migrate file:` re-capture latency of a mostly-lazy child (one
   fault per untouched page) — acceptable policy? Recorded, not gated.

## Implementation notes (as-merged, 2026-08-01)

1. **Gate 9b (run 16): GATE9B_PASS 12/12.** Numbers: capture 1351 ms;
   split 556 ms; **B1** spawn→injected-ready 510/513 ms (budget 4000);
   **B2** cont→G9_VERIFY_OK 113 ms (budget 5000), cont→G9B_LIGHT_OK
   113 ms (budget 3000); **B3** served to c2 9,437,184 B (9.4 MB, vs
   the ~170 MB full image; the light child's marker-prefix read plus
   boot resume is all it touched), served to c1 113,246,208 B (≥ the
   64 MiB marker, whose sha256 matched the parent's pre-fork value —
   16,384 pages through the fault path); **B4** c2's pc.ram Rss
   9,572,352 B vs c1's 113,340,416 B (a full materialization is ≥ ~150
   MB; never the full 512 MiB); **B5** c1's 32 MiB dirty left c2's
   1 MiB marker-prefix sha256 identical to the parent's, mem.pack
   byte-identical, join still succeeds. Regression: gate9a unmodified
   12/12, gate6 8/8, `cargo test -p agentvfs` 200/200, clippy clean.
2. **The postcopy form's two gate findings are recorded in the design
   journey** (vhost PAGEFAULT probe veto, then the rust-vmm mem-table
   echo gap — deadlock root-caused via strace + tracepoints). The
   marked local PAGEFAULT change was reverted when the form was
   abandoned; the fence is restored (`check-nydus-sync.sh` green).
3. **Findings the landed form hit and fixed, all recorded openly:**
   - *Run 3*: the gate's real capture has **9 ramblocks**, not 1 —
     the lazy discipline applies to the main `mem` block only; the
     small ROM/device blocks' pages ride the light stream verbatim
     (byte-equivalent restore outside the lazy block).
   - *Run 4/5*: device-state load reads guest RAM itself
     (`kvm-tpr-opt`'s `vapic_post_load` patches the option-ROM area
     of pc.ram — kvmvapic.c). Fixed two ways: the lazy block's
     sub-1 MiB pages ride the light stream (deterministic cover), and
     registration happens before the load (belt) — see next.
   - *Run 7/8*: the virtio-fs **vring restore** reads the guest's
     ring indices from guest RAM during the device load and got zeros
     (registration not yet live) → index mismatch → QEMU aborts (the
     observed "ECONNRESET" was the child dying). Fixed by booting
     children with **`-incoming defer`** and starting the load via
     QMP `migrate-incoming` only after the uffd registration and
     serve loop are live — the race is eliminated by construction.
   - *Run 9*: injection scratch on the child's stack tripped glibc's
     stack protector (`*** stack smashing detected ***`). Scratch now
     lives in a freshly injected anonymous `mmap` page.
   - *Run 10–14*: the light child's guest stalled at `read GO` — the
     host's 11-byte "GO_LIGHT 2" GO line arrived tail-truncated
     ("GO_LIGHT") because QEMU's chardev drops buffered bytes when
     the client closes immediately after the write. The gate's GO
     lines are now short ("GOL 2"), matching the established gate
     pattern; a `G9B_GOT_LINE` debug echo in the init pins what the
     guest received.
   - *Run 15*: `pc_ram_rss` keyed on the wrong VMA name (the memfd is
     named after the backend TYPE — `/memfd:memory-backend-memfd` —
     not `pc.ram`); measurement is by VMA size + `memfd` now.
   - The ptrace deadlock class (SA_RESTART-blocked syscalls never
     report a PTRACE_SYSCALL stop) was found in the hermetic tests:
     the injection uses the interrupt-stop's own RIP−2 gadget, no
     syscall-stop search.
4. **Suite state**: `cargo test -p agentvfs` 200/200 (5 memserve tests:
   maps parsing, clawback on a real memfd, the serve loop against an
   in-process uffd registration (page content + zero slots + served
   bytes), the page-light join round-trip through the 9a splitter
   (lazy pages omitted, sub-1 MiB + small blocks present), and the
   full ptrace hermetic — a spawned child is injected, faults, and is
   served from the fixture store). The uffd-backed tests skip cleanly
   when `/dev/userfaultfd` is inaccessible.
5. **Environment note**: the gate's uffd privilege is the
   user-sanctioned `chmod 0666 /dev/userfaultfd` (2026-08-01);
   restoring 0600 is safe, the gate re-checks and instructs.
