# AgentVFS Phase 10: Speculative Fork Workloads — speculative-chess on Real VM Fork

- Status: **landed** (2026-08-02; Gate 10 67/67 × 3 consecutive counted
  runs × 3 modes + 1 independent verification; budgets frozen in the
  gate header from warmup evidence before the counted runs — no
  miscalibrations)
- Parent: `docs/explore.md` Expected Progression ("PHASE 10")
- Prereqs: Phase 9c (FC virtio-fs device), 9d (FC memory CAS + uffd COW
  fork), 9e (cross-host fetch, optional here)

## Context

Every layer of the primitive is landed and gated: file-granular
checkpoint/rollback/branch over a lazy CAS base, CAS-shaped memory
snapshots, and N-way sandbox fork with runtime COW — on QEMU (Gates
0–9.7) and Firecracker (Gates 9c/9d/9e). But only gate scripts drive it;
no application has consumed the primitive. The project's standing
benchmark, `benchmarks/speculative-chess`, still *approximates* fork:
each speculative candidate is a host subprocess enrolled in a cgroup v2
and routed onto an AgentVFS fs-branch (`src/cgroup.py`,
`src/agentvfs.py:118-123`) — filesystem COW only, no memory state, no
guest. Phase 10 is the "what it was all for" step: run the real
fork-explore-commit workload on the real primitive and measure the
difference.

## Verified facts (from recon, 2026-08-02)

- speculative-chess today: `main.py --mode regular-native|regular|spec`;
  per ply, Actor and Speculator race (`src/runner_spec.py:216-233`); on a
  predicted hit, up to `k_launch` candidate workers (subprocesses,
  per-candidate cgroup) pre-compute replies on private fs-branches;
  `branch merge` on hit, ordered kill→unregister→destroy→delete on
  cleanup (`src/candidate_worker.py:15-19`). Metrics: per-ply
  `StepRecord` incl. `head_start_s`/`latency_saved_s`, control-verb
  journal, lossless postcondition (committed moves replay byte-equal,
  `runner_spec.py:432-437`).
- The real fork has no single verb; the proven composition (FC path,
  `scripts/gate9e-fc-crosshost.sh`): `PATCH /vm Paused` →
  `PUT /snapshot/create` → `memsnap split --firecracker` → per child:
  layered nydusd + `memsnap serve --firecracker` + `PUT /snapshot/load`.
  9d numbers: 157–176 ms resume, ~16.8 MB divergence/child.
- AgentENV's `SandboxBackend` (`thirdparty/AgentENV/src/sandbox/
  backend.rs:172-260`) is the interface shape to mirror — `pause()` /
  `snapshot()` / `fork(&[child_ids]) -> Vec<Result<child>>` — as a thin
  composition layer, **not** a general backend library (that is
  AgentENV's product; ours is the primitive).
- FC has native vsock; no guest networking needed for the control
  channel. Handshake (verified against
  `thirdparty/firecracker/docs/vsock.md`): host connects to the per-VM
  `uds_path` and sends `CONNECT <port>\n`, answered by `OK <port>\n`;
  vsock *listen* sockets survive snapshot resume, so forked children
  keep listening and the orchestrator reconnects per child (each child
  gets its own `uds_path` via `vsock_override`).
- **Spike, 2026-08-02** (`scripts/spike/spike-vmchild-merge.sh`, 30/30
  checks × 2 runs): nydusd's pack store has **no merge at all** — the
  HTTP API is exactly checkpoint/rollback/branch/create/branch/select/
  status; `branch merge` is C++-daemon-only and does not cross store
  layouts or store files (proven: 404/500 live). `parent_store` layering
  is a read-only lower *object* layer with child-local refs, exactly one
  level deep — winner→grandchild chains do not compose. The merge
  mechanism is therefore M3 (live file-apply, Design 3); M2 (offline
  graft + fast-forward ref) is recorded in the spike log for a future
  `--merge-from` primitive. Caveats that bind the composition layer:
  quiesce (flush + checkpoint) before any ref move or staged writes are
  silently discarded; a stopped nydusd appends a harmless Head record;
  parent store *files* must outlive every descendant that layers on
  them.

## Design

1. **Fork composition layer** (Python, lives in the benchmark; promote
   only if a second consumer appears): `FCForkBackend` with
   `snapshot()` / `fork(child_ids)` / `discard(child)` over the memsnap
   CLI + FC API socket, single host, eager restore (9d path). 9e lazy
   `--fetch` is a flag, off by default.
2. **Guest-side agent**: the game engine + agent loop move into the
   guest (rootfs fixture extended with python + deps — a fixture
   variant, not a change to the Gate 3/6 fixture). Host orchestrator ↔
   guests over vsock: small length-prefixed JSON protocol
   (`apply_move`, `reply_for(move)`, `extract_result`).
3. **spec mode rewiring**: Actor runs in VM0. Per ply, Speculator
   predicts on the host as today; on `k_launch`, the orchestrator pauses
   VM0 and forks N children; each child applies its predicted move
   in-guest and computes the reply; on hit the winner's result is
   extracted over vsock and its fs delta applied into VM0 at **file
   level** (M3, per the spike — with main frozen during speculation the
   3-way merge degenerates to "take the winner's changed paths";
   nydusd's pack store has no cross-store merge verb), then VM0
   checkpoints → R1; losers discarded (kill child's FC+nydusd, remove
   its store dir). Cleanup and ordering invariants mirror the current
   fail-closed sequence. Next ply forks fresh children from VM0's
   store — always 1-level layering (chains do not compose: a child sees
   exactly one `parent_store` level).
4. **The honest value knob**: the guest agent keeps an in-memory
   search/position cache. A forked child inherits it free (memory COW);
   a subprocess candidate rebuilds it from scratch. This is the only
   mechanism by which VM fork beats process spawn for this workload —
   LLM latency itself is already covered by the existing head-start
   mechanism — so the gate must isolate and report it. The knob and its
   setting are recorded in the results.
5. **Metrics**: keep `StepRecord` + verb journal + lossless
   postcondition; add per-candidate `fork_ms`, `child_first_byte_ms`,
   and divergence MB/child.
6. **Non-goals**: no general SandboxBackend crate; no QEMU variant; no
   cross-host run (9e fetch optional); no upstreaming; no changes to the
   landed 9c/9d/9e machinery (a bug found there gets its own fix commit
   and gate note).

## Gate 10 (sketch — budgets frozen pre-run from warmup evidence)

Same scripted game across four modes: `regular-native`, `regular`,
`spec` (cgroup, today's), `spec-vmfork` (new). Assertions: lossless
postcondition in all modes; per-candidate spin-up cost, subprocess vs
fork; `latency_saved_s` not regressed vs today's spec mode; divergence
MB/child within a 9d-derived budget; N=3 fork wall time. 3 consecutive
runs + 1 independent verification; miscalibrations stamped, not
retconned. Regression: Gate 9e + `cargo test -p agentvfs`.

## Risks / open questions

- LLM API latency dominates wall time; the cache knob must make fork's
  advantage visible without turning the workload into a demo rig —
  calibration is part of the gate's warmup evidence.
- The extended guest rootfs inflates the base image and boot time (new
  fixture variant; Gate 9c's budgets unaffected).
- The vsock channel is new code on both ends (guest agent + host
  client).
- ~~Branch-merge semantics for a VM child's layered store~~ — resolved
  by the 2026-08-02 spike (Verified facts): no cross-store merge exists;
  M3 live file-apply is the mechanism; 1-level layering only.
- Orphaned children on orchestrator crash: gate asserts no FC/nydusd
  process leaks after a killed run.

## Implementation notes

- Layout: `benchmarks/speculative-chess/src/vmfork/` (composition
  layer), `benchmarks/speculative-chess/guest/` (guest agent + rootfs
  build script), gate `scripts/gate10-spec-fork.sh`.
- Builds: `cargo build -p agentvfs --bin memsnap`; Firecracker via
  `( cd thirdparty/firecracker && LIBRARY_PATH=$PWD/build/seccomp-shim
  cargo build )`.
- Reuse orchestration patterns from `scripts/gate9e-fc-crosshost.sh`
  (`fc_call`/`fc_must`, snapshot sequence, layered nydusd).

## Landed implementation notes (2026-08-02, Gate 10)

- Deterministic engine shared host↔guest (`src/det_engine.py`):
  `search_reply` is argmax over per-move SHA-256 scores keyed by FEN —
  the score form, not the earlier hash-index form, because quantized
  shifts on the index scheme made Speculator hits binary (100%→~5%) and
  no honest tunable predictor existed. `spec_shift=254`,
  `cache_cost_s=0.5` freeze a 16-ply scripted game at 18/30 hits
  (`config.det.yml`).
- M3 channel confirmed: the dual-frontend nydusd (vhost-user + host
  FUSE) is provably unsupported (clap `args_conflicts_with_subcommands`,
  single-frontend dispatch, single-writer store) — file-apply runs over
  vsock through the guest's own virtio-fs mount via agent
  `read_file`/`write_file` ops (path-traversal-guarded, size-capped).
- Restore requirement found during bring-up: `PUT /fs` must use the
  relative socket name with per-instance FC cwds (the rust-vmm vhost
  `Listener` unlinks the socket file on drop; the recorded name must
  resolve against each child's own cwd).
- Guest memory floor is 256 MiB — 128 MiB rejected on evidence
  ("Initramfs unpacking failed: write error"; the 69 MiB initramfs does
  not unpack beside the kernel). Stamped in config + gate header.
- vmfork `latency_saved_s` convention: a cache-hit child reports the
  *avoided* build cost so the metric is comparable across mechanisms;
  raw values preserved in `results/candidates.csv`.
- All children speculate and are joined (not kill-losers-mid-flight) for
  complete per-candidate telemetry.
- cgroup delegation on this host is provisioned via the docker daemon
  (no systemd delegation for the benchmark user; same fabric-ownership
  class as Gate 9e's docker network) — documented in the gate header.
- The LLM modes (`regular-native`/`regular`/`spec`) are untouched and
  remain the regression baseline; `src/metrics.py` only extends the
  spec-prefix for `spec-*` names.
