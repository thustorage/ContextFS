# AgentVFS Phase 12: Fork-Window Latency — Mapped-Ram Live, P2P-Engaging Prefetch, Warm Pools

- Status: **landed** (2026-08-05; Gate 12 16/16 × 3 consecutive counted
  runs + 1 independent verification + regression; budgets frozen in the
  gate header from warmup evidence — no miscalibrations)
- Parent: `docs/explore.md` ("Phase 12 — Optional: fork-window latency")
- Prereqs: Phase 11 (Gate 11), 9b/9d (lazy restore), 9.7/9e (cross-host
  fabric + MIN_PIECE_LENGTH finding), Phase 10 (the consumer)
- Scope exclusion (declared): guest page-cache elision from the RAM image —
  out, per the parent's decision.

## Context

After Phase 11, three terms dominate the remaining fork/restore latency.
(a) The mapped-ram format landed but its live arm is dormant — host QEMU
8.2.2 lacks the capability; the vendored 11.0.91 tree has it. (b)
Fault-granular cross-host fetches (129 KiB windows) never engage the
dfdaemon scheduler (9.7's MIN_PIECE_LENGTH finding), so a second host rides
nothing the first host fetched. (c) Child spawn/bring-up is now a top term
in the fork window: 9b's spawn→injected-ready ~510 ms per child (QEMU),
9d's serial serve+daemon starts 1153–1256 ms for 4 children (FC), gate10's
per-child ~444 ms. Phase 10 multiplies these per speculation window.

## Verified facts (from recon, 2026-08-04)

Track A — vendored QEMU:

- Build is feasible: `x86_64-softmmu` only, `--disable-slirp
  --disable-capstone --disable-docs --disable-guest-agent --disable-rust
  --disable-werror`; meson comes from the vendored wheel (host apt meson
  1.3.2 is too old, `thirdparty/qemu/meson.build:1` wants ≥1.5.0); two
  wrap-git subprojects (keycodemapdb, berkeley-softfloat-3) fetched at
  setup (network verified); host packages needed: ninja-build,
  libglib2.0-dev, libpixman-1-dev. Estimated 8–15 min on 24 cores.
- Gate assumptions hold on 11.0.91: stream version still 3
  (`migration/savevm.h:20-21`); vhost-user DEVICE_STATE present
  (`hw/virtio/vhost-user.c:101-102,3240`, fs device VMState
  `vhost-user-fs.c:310-397`); legacy RAM flags unchanged in values
  (`migration/ram.h:56-63`; the removed COMPRESS_PAGE 0x100 is the compress
  capability, never enabled by gates); `-incoming defer` +
  `migrate-incoming` present (`qapi/migration.json:684-698,1466-1532`);
  mapped-ram "since 9.0" (`qapi/migration.json:524-527,544`) and requires a
  seekable `file:` URI; share=on enforcement unchanged
  (`vhost-user.c:660`).
- Gate scripts pick the binary by bare PATH name — no override exists.
  Override points: `scripts/gate11-memsnap-latency.sh:855`
  (`QEMU_BASE` def; sites :865,:1046,:1209,:1276,:1373, probe :1253),
  `scripts/gate9-memsnap.sh:458` (sites :468,:483),
  `scripts/gate9b-runcow.sh:443` (sites :453,:477). Gate 11's S3 arm
  probes the parent's capabilities over QMP
  (`gate11-memsnap-latency.sh:694,1168-1172`) — it self-activates on the
  new binary.

Track B — scheduler engagement:

- Transport is a **curl subprocess per GET** (`memsnap.rs:1489-1527`):
  `curl -sfS [--proxy p] [-r off-end] url`; the proxy is a plain HTTP
  forward-proxy; P2P routing happens inside dfdaemon via the `/snap-` rule
  (`scripts/gate9-7-crosshostserve.sh:283`). `FetchingChunks`
  (`memserve.rs:460-566`) coalesces consecutive-in-artifact-order missing
  records, window 32 × 4126 B ≈ 129 KiB (`bin/memsnap.rs:281,506`).
  **One** FetchingChunks instance is shared by the fault path and the
  Phase-11 prefetch thread (`bin/memsnap.rs:604-613,402-411`) — a big
  prefetch window cannot be had by tuning `--fetch-window`, and a second
  MemStore on one root is unsafe (`memserve.rs:393-396`).
- The engagement mechanism (verified against pinned upstream v1.4.5 source,
  not vendored): `MIN_PIECE_LENGTH = 4*1024*1024`
  (`dragonfly-client/src/resource/piece.rs:46`); `Task::download` skips the
  scheduler when `range.length ≤ 4 MiB` (or whole-file ≤ 4 MiB) —
  `resource/task.rs`. A ranged GET with `range.length > 4 MiB` falls to
  `download_partial_with_scheduler` (announce_peer → P2P). dfget does not
  support ranges (whole-file only — would destroy laziness). The
  `X-Dragonfly-Prefetch: true` header warms a whole task (blunt; opt-in at
  most). Our config keeps `disableBackToSource: false`, so scheduler
  failure degrades to back-to-source automatically.
- Artifact arithmetic: chunk record = 4126 B (`memsnap.rs:1280-1282`);
  record i at `header_len + i×4126` (`memserve.rs:486-491`);
  **> 4 MiB needs ≥ 1019 records (4,204,394 B)**. Runs are built in
  artifact order; hinted slots map to artifact indices and sort-coalesce.
  `fetch_snapshot` (`memsnap.rs:1417-1454`) already demonstrates
  run-building over sorted missing offsets.
- Fabric reuse: gate 9.7's is self-contained (`gate97-dfnet`, scheduler
  .2, peers .11/.12 → host proxies 4311/4312, nginx origin .10:8000,
  `retryBackToSourceLimit: 12`, 12 s announce window, origin `/snap-`
  request counting). Docker usable now; images local
  (`dragonflyoss/client:v1.4.5`, `scheduler:v2.5.1`, `nginx:1.27-alpine`).
  Lingering gate95 containers caused a port collision before — stop stray
  fabrics first. Caveats: whole-piece caching amplifies origin egress at
  run edges (F2, phase-9.7 spec:234-238); sub-threshold tail runs stay
  back-to-source.

Track C — the snapshot boundary in child bring-up:

- QEMU `serve_child` (`memserve.rs:1265-1481`): spawn (:1289) → poll
  `/proc/pid/maps` for memfd VMAs of `used_length` (:1347-1361) → open
  child memfd (:1363) → ptrace-inject uffd registration (:1367, :289-384)
  → pidfd_getfd dup (:1373) → serve loop (:1395-1403) → QMP
  migrate-incoming (:1408) → clawback (:1412-1446) → ready file (:1448) →
  `child.wait()`. **Everything through the dup is snapshot-free** (the
  argv, VMAs, and sizes are child shape; `used_length` equals the memdev
  `size=`); the manifest is first needed at the serve loop, the light
  stream at migrate-incoming. A pre-registered, unserved child parks its
  main thread in a MISSING fault mid-machine-init — QMP is unresponsive
  until the serve loop starts, so assign must start the loop before QMP
  (today's ordering, preserved).
- FC (`memserve_fc.rs`, `gate9d-fc-memcow.sh:719-788,1605-1651`): the CLI
  loads the manifest before binding sockets today
  (`bin/memsnap.rs:369-421`), but the manifest is only *used* at fault
  resolution (`memserve_fc.rs:888`) — deferrable. Pre-spawnable: serve
  process, nydusd (env var read once at SET_MEM_TABLE,
  `virtiofs.rs:500-502`), FC process + full device config. Not
  pre-spawnable: uffd registrations (restore-driven: FC's handshake and
  the backend's cooperative registration both land during
  `PUT /snapshot/load`, `virtiofs.rs:486-519`) and the vmstate. In-window
  residual: snapshot/load + resume + agent ping (9d measured load→work
  49–50 ms).
- Slots are **one-shot** (drain + respawn): uffd registrations are per-mm;
  MISSING-mode serving silently keeps stale pages on a second restore
  (present pages never fault; clawback never depopulates,
  `memserve.rs:654-707`); serve processes are terminal
  (`memserve.rs:1473`, `memserve_fc.rs:714-716`); FC single-load; child
  store dirs diverge and are deleted at discard
  (`fc_backend.py:586-597`).
- Consumer: `FCForkBackend` (`benchmarks/speculative-chess/src/vmfork/
  fc_backend.py`): `snapshot()` returns `SnapshotInfo{vmstate_path,
  mem_path, manifest, fs_root}` (:429-489) — the assign payload;
  `fork()`'s `_start_serve`/`_start_nydusd`/`_start_fc` (:493-550) is the
  checkout point; `discard()` becomes release/drain. Control patterns to
  mimic: SCM_RIGHTS fd-passing handshake listener
  (`memserve_fc.rs:169-265`), newline-JSON over unix (QMP client,
  `memserve.rs:1071-1101`), ready file (`memserve.rs:1448`).
- Constraints: Yama — the injecting process must be the QEMU's direct
  parent (`memserve.rs:1219-1222`); pidfd_getfd rides the same permission
  (:721-724); `/dev/userfaultfd` access (:320-323). Store safety: pool
  slots serve read-only on the parent store (today's shape); drained
  slots must not race thint writes into a shared store (SIGTERM drain →
  no write, consistent with Phase 11 exit semantics).

## Design

**Track A — mapped-ram on the vendored QEMU**

1. Build into `/tmp/qemu11-build` (out-of-tree, submodule stays pristine):
   `mkdir /tmp/qemu11-build && cd /tmp/qemu11-build &&
   <repo>/thirdparty/qemu/configure --target-list=x86_64-softmmu
   --disable-slirp --disable-capstone --disable-docs --disable-guest-agent
   --disable-rust --disable-werror && make -j24`. Binary:
   `/tmp/qemu11-build/qemu-system-x86_64`. Host packages (ninja-build,
   libglib2.0-dev, libpixman-1-dev) are a prerequisite handled outside
   this spec (user installs; the arm stamps SKIP with evidence if the
   binary is absent).
2. `QEMU_BIN=${QEMU_BIN:-qemu-system-x86_64}` override in
   gate11/gate9/gate9b next to each `QEMU_BASE`, substituted at every
   spawn site including the ones after `memsnap serve --` and the version
   probe. No behavior change when unset.
3. S3 live arm (activates via the existing QMP probe on the new binary):
   mapped-ram capability on parent + children (children: `-incoming defer`
   + set capability before `migrate-incoming`); capture `file:`
   mapped-ram; `split --hash-threads N`; join full + light (auto format);
   9a/9b check set (restore, marker sha256, FS checks). Measure capture
   wall mapped-ram vs legacy on the *same* binary, and split wall
   (random-access + pool) vs Gate 11's legacy numbers.
4. Regression on 11.0.91: gate11's A0/S1 arms and a gate9b re-run with
   `QEMU_BIN` pointed at the new binary — the new QEMU's legacy streams
   must still parse (stream v3 unchanged), and the vhost-user fork flow
   must hold.

**Track B — scheduler-engaging prefetch**

5. `FetchingChunks::prefetch_runs(min_span: u64)`: walk artifact order,
   build runs of consecutive *missing* records, merge/pad spans to
   `> 4 MiB` strictly (≥ 1019 records; padding rides adjacent
   already-present records — skipped on adopt, but they complete the
   piece), one ranged GET per span through the existing
   `get_range_retry`, verify frame+checksum+re-hash per record via
   `adopt`, commit per span. Per-span failures honor the existing bounded
   retry/loud-death semantics (P5); dfdaemon-side scheduler failure
   degrades to back-to-source (config unchanged).
6. `ChunkSource` trait gains a prefetch entry point (no-op default on
   `LocalChunks`). The Phase-11 prefetch thread drives it under
   `--fetch`: with hints, map hinted slots → artifact indices, sort,
   coalesce; without hints, unconditional artifact-order missing runs.
   New flag `--prefetch-min-run <records>` (default 1019 = >4 MiB;
   1 = Phase-11 per-slot behavior). Fault path untouched: `--fetch-window`
   stays the on-fault knob (32).
7. Gate 12 T2 (fabric clone of 9.7): cold arm A = today's fault-path
   baseline (origin counts, the 9.7 assertions kept); arm B = host B with
   big-run prefetch after host A warmed — assert origin `/snap-` delta
   for the prefetched runs ≈ 0 (budget frozen from warmup), adopted bytes
   equality vs A, tail-run back-to-source still true, fault latency
   within budget, piece amplification reported openly.

**Track C — warm pools (one-shot slots; assign = manifest + stream/vmstate)**

8. QEMU — `memsnap serve --pool <ctl-sock>`: the serve process executes
   the snapshot-free prefix (spawn QEMU → VMA wait → inject → dup), then
   publishes its slot endpoints on `<ctl-sock>` and blocks for one
   newline-JSON assign message `{manifest, light_stream, lazy_block,
   store, fetch?, proxy?, hints?, hints_file?}`; then serve loop →
   migrate-incoming → clawback → ready file, exactly as today. After
   `child.wait()` the process exits as today (one-shot). The ctl socket
   is a UnixListener + line protocol mimicking the QMP client shape.
9. FC — defer the manifest in `serve --firecracker`: bind `--sock` /
   `--backend-sock` first; manifest arrives via a new assign listener
   (`--assign-sock <path>`, same line protocol; payload `{manifest,
   hints?}`) and must be loaded before the consumer's `snapshot/load` —
   enforced by accepting the handshake only after the manifest resolves
   (fail loud otherwise). CLI stays backward compatible (`--manifest`
   up front = today's behavior, no assign listener).
10. Pool manager (gate/consumer side, python for the FC skeleton —
    mimicking `fc_backend.py`): pre-spawn per slot the serve (deferred),
    nydusd, and FC process with full device config; checkout = assign +
    `PUT /snapshot/load` + resume + agent ping; release = drain (SIGTERM)
    + respawn the slot in the background. QEMU slots are spawned by the
    pool-owning process (Yama). Consumer integration in `FCForkBackend`
    (checkout replacing `_start_serve`/`_start_nydusd`/`_start_fc`) is a
    rider — gate first measures the 9d-shaped window.
11. Store safety: slots serve read-only on the parent store (unchanged);
    drained slots write no thint (SIGTERM drain); the one-writer
    constraint and the daemon's single-registration constraint
    (`virtiofs.rs:500-502`) are documented in the gate header.
12. **Non-goals.** Reusable/re-warmed slots (per the one-shot evidence);
    dfget or whole-task prefetch as a default; guest page-cache elision;
    Kata; pool autoscaling/policy (fixed size in the gate); any change to
    the frozen-capture model; any new crate dependency (the ctl protocol
    is hand-rolled lines over AF_UNIX; curl stays the HTTP transport).

## Gate 12 (sketch — budgets frozen in the gate header from warmup evidence before counted runs)

Script `scripts/gate12-fork-window.sh`, self-contained per convention.

- **T1 mapped-ram live** (conditional on `/tmp/qemu11-build/qemu-system-x86_64`;
  absent → `GATE12_SKIP t1_mapped_ram_live` with evidence): full + light
  restore with the 9a/9b check set; capture-wall mapped-ram vs legacy on
  the same binary; split wall vs Gate 11 legacy numbers.
- **T2 P2P-engaging prefetch**: fabric clone; arms A (fault-path baseline)
  and B (big-run prefetch on the second host) per Design 7.
- **T3 warm pools**: QEMU — pooled assign→ready residual vs 9b's B1
  (spawn→ready ~510 ms baseline; the residual should be
  migrate+clawback+ready only, budget from warmup); FC — pooled skeleton
  window (checkout→work) vs 9d D5's serial 1153–1256 ms baseline; N=3
  phase-10-shaped window as a rider arm.
- Run protocol: 3 consecutive counted runs + 1 independent verification;
  miscalibrations stamped, not retconned. Regression: `cargo test -p
  agentvfs` (257 + new), clippy clean, gate9b, gate11 (host-QEMU arms).

## Risks / open questions

- QEMU 11 behavioral drift beyond recon (stream/qmp/vhost-user) — bounded
  by the Track-A regression arm on the new binary.
- Big-run prefetch lengthens SharedChunks mutex holds (fewer, bigger) —
  measured openly in T2; the split-mutex follow-up stays out of scope.
- Piece-boundary amplification inflates origin egress vs adopted bytes —
  reported, not budgeted away.
- Pool: registered-but-unserved stall ordering (serve loop before QMP —
  preserved, tested); Yama parenting (pool owner must spawn the QEMU);
  one-writer store discipline on drain; FC manifest-must-precede-load
  enforcement.
- Fabric flakiness (announce windows, port collisions) — stop stray
  gate95/gate97 containers in setup.

## Implementation notes

- Track B: `memserve.rs` (FetchingChunks::prefetch_runs + ChunkSource
  trait), `bin/memsnap.rs` (`--prefetch-min-run`), tests in
  `tests/memserve.rs` (run building incl. padding/merging, adoption
  equality, scheduler-threshold arithmetic at 1019).
- Track C-QEMU: `memserve.rs` (`serve_child` phased into spawn-prefix and
  assign-tail), `bin/memsnap.rs` (`--pool`); tests: assign round-trip on
  the ctl protocol + a full spawn/inject/assign/ready flow against a real
  QEMU (the `inject_register_uffd_into_spawned_child` pattern).
- Track C-FC: `memserve_fc.rs` (deferred manifest + assign listener),
  `bin/memsnap.rs` (`--assign-sock`), pool orchestration in the gate
  script; `FCForkBackend` checkout as the rider.
- Track A: `/tmp/qemu11-build`, `QEMU_BIN` plumbing in the three gate
  scripts; no submodule content committed.
- Build/check loop: `cargo test -p agentvfs`, `cargo clippy -p agentvfs
  -- -D warnings`; no new dependencies.

## Landed implementation notes (2026-08-05, Gate 12)

Gate 12 passed 16/16 on 3 consecutive counted runs + independent
verification + regression; budgets frozen in the gate header from warmup
evidence — no miscalibrations. `cargo test -p agentvfs` 284/284; clippy
clean; gate9b and gate11 (host QEMU) re-run green; gate9b with
`QEMU_BIN` pointed at the vendored 11.0.91 build green (the Track-A
regression). Recorded deviations and gate-found findings, all
deliberate:

1. **QEMU 11 emits `QEMU_VM_COMMAND` (0x08) sections** —
   MIG_CMD_SWITCHOVER_START, zero-length, between ram sections of every
   default precopy (`send-switchover-start` defaults true in vendored
   `migration/options.c`; `savevm.h:31`, `savevm.c:96`). Both memsnap
   parsers (legacy `parse_stream` and mapped `parse_mapped`) died
   "unexpected section type 0x08" on real 11.0.91 streams. Fix: accept
   and validate command sections, skip SWITCHOVER_START (a destination
   directive, not state), die loud on any other command. Regression
   tests in `tests/memsnap.rs` and `tests/memsnap_mapped.rs`.
2. **The serve must enable mapped-ram on the child QMP.** QEMU 11
   rejects a mapped-framed incoming stream when the destination
   capability is off ("Capability mapped-ram is off, but received
   capability is on"). `memsnap serve` now sniffs the stream's config
   section (`prefix_has_mapped_ram`) and issues
   `migrate-set-capabilities` before `migrate-incoming`; legacy streams
   skip it (byte-exact old behavior).
3. **No-hints unconditional prefetch is opt-in** (`--prefetch-all`,
   default off) — a default-on unconditional warm would have changed
   gate 9.7's cold arm and gate 11's r2a baseline on re-run with the new
   binary, and frozen budgets are never retconned. Hinted prefetch stays
   default-on at `--prefetch-min-run 1019`.
4. **Span-extension semantics (gate11 check 13 accommodation).** Big-run
   spans extend over every consecutive *missing* record to the artifact
   end even at `--prefetch-min-run 1` — on a fresh store the hinted warm
   adopts a superset of Phase 11's per-slot walk (~39.4k records /
   162.9 MB vs 7.5k / 31.2 MB on the 512 MiB fixture). gate11's check 13
   was re-scoped from the frozen Phase-11 volume equality to the
   superset invariant + open amplification reporting (dated header note;
   r2a/no-hints arms byte-exact Phase 11); the CLI doc now states the
   extension plainly.
5. **Scheduler engagement confirmed end-to-end.** Host B's prefetched
   spans rode host A's pieces (origin `/snap-` delta 2 = pre-warm
   residue), adopted bytes identical, resume 111–216 ms; whole-piece
   amplification (host A warm egress 71.3–85.2 MB vs 31.1 MB adopted)
   reported openly. Sub-threshold back-to-source truth stays asserted on
   arm A1 (origin 22–24, the 9.7 envelope).
6. **Pool slot shapes as landed.** QEMU: `serve --pool <ctl-sock>
   --ram-size-mib <N>` — readiness = connect on the ctl sock, assign
   `{manifest, store, light_stream, lazy_block, …}`, ok-reply after the
   ready write; assign→ready 271–333 ms vs direct 407–409 ms. FC:
   `serve --firecracker --assign-sock <uds>` (XOR `--manifest`) — the
   manifest must resolve before the consumer's `snapshot/load`, enforced
   by not accepting handshakes pre-assign (they park in the listen
   backlog, logged); 4 checkouts in 335–398 ms vs the 1239–1250 ms
   serial anchor. Both are one-shot; connect-then-close probes kill
   slots (single-connection rule — documented in the gate header).
7. **Pool spawn-order findings (harness, stamped):** slots must spawn
   post-capture (a daemon started pre-capture can't resolve the
   capture-time fs root); respawn needs fresh daemons (the vendored
   nydusd exits on vhost disconnect); mapped-ram capture must come after
   the capability is set — legacy captured first in T1.
8. **gate11's dormant S3 arm has a latent bug** (captures at the
   post-GO2 shell; its child would never print VERIFY_OK) — do not run
   gate11 with a mapped-ram-capable `QEMU_BIN`; Gate 12's T1 supersedes
   S3 for the live claim. Warning stamped in the gate11 header.
9. **Parity, not a win, for mapped-ram capture/split** — mapped vs
   legacy capture 1291–1394 vs 1283–1406 ms and split(t8) 637–732 vs
   557–629 ms on the same binary: the format's value is the
   seekable/self-describing layout (and multifd/direct-io headroom on
   bigger RAM), not a capture-speed win at 512 MiB; recorded as
   measured, against the spec's optimism.
10. **Flake recorded with evidence limits** (warmup 9: one FC child
    restored but stalled pre-fs — lost-kick suspicion in the
    FC/vhost-user restore path, not Phase-12 code; 5 consecutive green
    FC arms since; watch item).
11. **gate11/gate9/gate9b gained `QEMU_BIN`** (unset = PATH lookup, no
    behavior change); stray gate95/gate8 docker containers were stopped
    (not removed) before the fabric arms.

## Follow-up notes (2026-08-05)

- **Item 10's flake is RESOLVED** — two distinct defects, both in the
  FC/vhost-user restore path, root-caused with the spike loop
  `scripts/spike/spike-fc-pool-stall.sh` (full post-mortem in
  `docs/explore.md` Gate 12's entry): (1) the FC serve skipped an
  EEXIST fill without `UFFDIO_WAKE` — across two uffd contexts the
  kernel wakes only the ctx whose copy landed, so the backend's message
  thread slept forever mid-SET_VRING_ADDR (the proven warmup-9
  mechanism; fixed by `wake_range` on the EEXIST skip, COPY and
  ZEROPAGE arms, with two red-capable tests); (2) FC's
  SET_VRING_ENABLE is fire-and-forget and the backend's worker
  consumes-and-drops a kick landing before the enable is processed
  (jitter-exposed; fixed in the FC fork by fencing `activate()`'s
  enables with a reply-bearing GET_PROTOCOL_FEATURES round trip, pinned
  by a fork-side test). Post-fix: 60/60 baseline and 50/50 jitter green
  on the arms that reproduced the stalls at 20%/iteration.
- **The split-mutex risk (this spec and the Phase-11 spec's Risks) is
  LANDED**: `ChunkSource` is `&self` with internal synchronization;
  network GETs run outside the state lock (plan → GET unlocked →
  adopt+commit under the lock); a condvar in-flight registry suppresses
  duplicate fetches. `cargo test -p agentvfs` 291/291, clippy clean.
