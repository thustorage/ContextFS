# DeltaBox Simulation: Mechanism-Faithful Userspace Baseline

- Status: **landed (component gates)** (2026-08-06; Gate 13
  `scripts/gate13-deltabox-sim.sh` 3/3 counted runs; budgets frozen in
  the gate header — no miscalibrations)
- Parent: `docs/superpowers/specs/2026-08-06-agentvfs-agent-state-baselines-design.md`
  (the R3 evaluation this baseline plugs into); `docs/DeltaBox.pdf`
  (arXiv 2605.22781 — the simulated system)
- Discussion: 2026-08-06 — user direction: DeltaBox has no public artifact
  (parent recon item R1 resolved below); analyze the difficulty of
  implementing one and design a simulation. This spec is the outcome. It
  amends two lines of the parent spec, recorded in item 9.

## Context

The parent spec's DeltaBox row is paper-cited only, with the risk recorded
plainly: the strongest academic baseline then carries no measured cells.
This spec replaces that row with **deltabox-sim**, a mechanism-faithful
userspace simulation built from stock components (stock kernel, stock CRIU,
stock overlayfs, stock XFS), plus **deltabox-paper**, the cited-numbers
column, kept strictly separate.

Simulation is viable because every DeltaBox number except one decomposes
into stock-software-measurable pieces. From the paper: coupled checkpoint is
14.57 ms of local OS work (DeltaFS ioctl 1.12 + incremental dump and
template fork 13.45; agent-perceived ≈ 0 — masked under the LLM window);
restore fast 5.14 ms (FS switch 1.66 ∥ template fork 3.75); restore slow
8.04 ms (FS switch 1.66 ∥ CRIU lazy-pages 7.25); write amplification O(4KB)
via stock XFS reflink copy-up (`vfs_clone_file_range`); raw template-fork
cost is a stock-kernel truth (their Table 3: p50 0.57 ms at N=1, 15 MB RSS).
The only number the custom kernel module owns is the 1.66 ms layer-switch
ioctl; that number stays paper-credited (deviation D1).

## Implementation difficulty (why simulation, not reimplementation)

Assessed from the paper's design description (§4–§5):

- **DeltaFS kernel module — hard, 1.5–3 engineer-months.** Runtime
  layer-stack reconfiguration cuts into overlayfs's deepest invariant (the
  layer array is mount-time-immutable throughout `fs/overlayfs/`): private
  mount clones, atomic array swap under spinlock, RCU-deferred cleanup,
  cache revalidation, per-inode generation counters, write-path
  re-resolution, copy-up race discrimination. Unmergeable upstream; ports
  per kernel version; requires a custom guest kernel — which contradicts
  this project's stock-guest-image constraint (Phase 9c). ~60–70% of a
  faithful reimplementation's cost.
- **DeltaCR userspace orchestration — medium, 3–6 weeks.** The paper states
  it "layers over existing CRIU primitives (incremental dump, lazy-pages,
  userfaultfd, soft-dirty)". The engineering is a daemon plus CRIU corner
  cases (sockets, external fds — the reason their NPD exists).
- **StateManager / GSD / Firecracker plumbing — low-medium, 1–2 weeks.**
  Their FC usage is vanilla; all C/R executes inside the guest.
- **Custom kernel + XFS image pipeline — low** engineering, standing
  toolchain burden.

Faithful reimplementation total: ~2–4 engineer-months, dominated by the
kernel module. This simulation: ~2 weeks, and its CRIU orchestration layer
is simultaneously the CRIU half of the parent's git-worktree+CRIU and
BranchFS+CRIU baselines — one orchestrator, three fs backends.

## Verified facts (paper + recon, 2026-08-06)

- **Parent R1 resolved: no public DeltaBox artifact exists.** arXiv
  (2605.22781 v1/v2) and code search find only the paper and reviews of it;
  no DeltaFS module, no patched CRIU, no organization repository.
- DeltaCR needs no CRIU patch: incremental dump (`--track-mem`
  `--prev-images-dir`), `--leave-running`, `lazy-pages` over userfaultfd are
  all stock CRIU (paper §5.2). `criu` is **not installed on this host** —
  parent recon item R4 covers installation and workload dumpability.
- Stock overlayfs has no runtime layer restack (the paper's core
  motivation, §4.1). The userspace approximation is the snapshot-remount
  sequence: rename the upper, mount a fresh overlay with the extended lower
  stack, `umount -l` + `mount --move` onto the live mountpoint. Overlayfs
  supports up to 500 lowers; lookup cost grows with chain depth — true for
  DeltaFS's accumulated lowers identically, and both prune via GC.
- XFS reflink copy-up is stock (`vfs_clone_file_range` → extent sharing);
  `mkfs.xfs` is present on this host (`/usr/sbin/mkfs.xfs`). ext4 vs
  XFS-without-reflink vs XFS+reflink is the paper's own ablation (their
  Fig. 11).
- Template fork requires agent cooperation in DeltaBox itself: their
  `agent.py` self-forks at a main-loop quiescent point on a control-FIFO
  request (paper §4.2.1, §5.2). An equivalent shim inside our replay driver
  is fidelity, not license.
- The frozen replay format (`benchmarks/trajectory-gen/pi_session_to_replay.py`)
  drops read-only tool steps, and replay has no live network (parent spec
  requirement 1) — the two facts that remove DeltaBox's NPD and most CRIU
  dumpability hazards.
- The parent spec already mandates think-gap replay with amortization
  fairness (item 3): mechanisms that hide work in think time (DeltaBox's
  async dump pipeline) must not be penalized. deltabox-sim's checkpoint
  masking rides that clause.

## Design

1. **Placement and shape.** `deltabox-sim` is a process-level baseline on
   the host (privileged container or mount namespace; mount/umount need
   CAP_SYS_ADMIN), implementing the parent's verb set: `exec`,
   `checkpoint`, `fork N`, `rollback`, plus probes. The paper sanctions
   container-level deployment ("can also be used by container-based sandbox
   systems, e.g., deploying DeltaFS for Docker containers"). Code lives in
   `baselines/deltabox-sim/` (orchestrator + overlay-snapshot fs backend +
   driver shim), wired into the R3 harness wherever the sibling CRIU
   adapters land. The orchestrator ("GSD-sim") is shared with the
   git-worktree and BranchFS CRIU baselines; the fs backend is the
   pluggable slot.
2. **DeltaFS-sim (fs backend: overlay-snapshot).** Layout per instance:
   `base/` (read-only lower = the canonical instance rootfs), `upper/`
   (active), `layers/<k>/` (frozen uppers), workspace mount on top.
   - *checkpoint k*: at the CRIU SIGSTOP barrier (the pairing instant —
     memory and fs are captured at the same quiescence, as in the paper's
     §3.3 protocol): `rename(upper → layers/k)`, mkdir fresh `upper`,
     assemble the new lower stack (`layers/k : … : layers/1 : base`), mount
     a fresh overlay at a staging point, `umount -l` the workspace,
     `mount --move` the new mount onto it, record the layer-stack config in
     the snapshot index. All metadata operations; no data copy.
   - *rollback to k*: assemble the target stack (base + layers up to k),
     fresh mount, move. O(1) metadata.
   - *store*: XFS with reflink (dedicated volume, else a loop-mounted XFS
     image — freeze at recon; loop adds an I/O layer, stamp if used), so
     copy-up clones extents and write amplification is 4 KB-granular. An
     ext4 arm reproduces the paper's no-reflink ablation; matching their
     Fig. 11 contrast direction is a gate assertion (G1).
   - *chain depth*: GC prunes layers of unreachable nodes with the paper's
     reachability rule (kept nodes plus ancestors on the incremental
     parent chain). Depth at benchmark scale (tens of checkpoints) sits far
     under the 500-lower kernel cap.
3. **DeltaCR-sim (memory half, stock CRIU).**
   - *checkpoint*: async worker runs `criu dump --track-mem
     --prev-images-dir=<prev> --leave-running` of the driver process tree
     to tmpfs; synchronously, the driver executes its fork shim at the
     checkpoint verb (a quiescent point): parent SIGSTOPs into the
     **template pool** keyed by label, child continues as the active
     driver. The async dump overlaps the following replayed think gap
     (inference masking, per the parent's amortization clause).
   - *restore fast (template hit)*: SIGKILL the active driver, fs backend
     switches stacks, the frozen template `fork()`s, child SIGCONTs. The fs
     switch runs concurrent with the fork — the paper's ∥ structure
     (1.66 ∥ 3.75 → 5.14 ms).
   - *restore slow (template evicted)*: `criu restore --lazy-pages` with
     the lazy-pages daemon serving from the tmpfs image chain; after the
     restored process stabilizes, freeze it back into the pool (the paper's
     refill behavior).
   - *pool*: bounded at N_tpl (configurable, frozen pre-run), LRU eviction;
     eviction degrades restore latency, never correctness (the dump chain
     persists).
   - *async-warm*: orchestrator thread on a separate CPU (taskset) walks
     the new child's anonymous writable VMAs (`/proc/<pid>/maps`) and
     reads-then-rewrites one byte per page via `/proc/<pid>/mem`,
     concurrent with the resumed child — the paper's §4.2.2, pre-paying
     CoW faults off the critical path.
   - *fork N (fanout shape)*: the paper's Topology A — N template forks,
     each child in its own mount namespace with a private fresh `upper`
     over the shared frozen lower stack (kernel pages and overlay lowers
     CoW-shared across children). This is the honest analog of DeltaBox's
     in-VM N-branch semantics; per-child fs isolation via private uppers.
4. **Semantics asymmetry kept faithful.** The template captures only the
   driver process (fork copies one process); a background subprocess
   spawned by an `exec` step is captured by the CRIU dump chain but **not**
   by the template — identical to DeltaBox, whose SIGKILL-the-agent restore
   orphans background work with memory un-restored. The parent's A2
   background-subprocess probe therefore demonstrates a real DeltaBox
   limitation on the simulation rather than an artifact of it; record the
   fast/slow-path divergence as a findings row.
5. **Deviations and credits (the honesty section).** Every measured
   deltabox-sim cell is marked `simulated`; paper-cited cells stay in the
   separate `deltabox-paper` column. Never mix in one cell.
   - **D1 — layer-switch cost.** Measured remount+move (a few ms, grows
     with lower depth) vs the paper's 1.66 ms kernel ioctl. Headline
     comparisons credit DeltaBox with 1.66 ms, paper-cited; the measured
     remount distribution is reported alongside. Same convention the paper
     itself uses for CubeSandbox.
   - **D2 — open-fd semantics.** Pre-checkpoint open fds keep writing into
     the detached old upper; DeltaFS's lazy switch would re-resolve them
     into the new upper. Quiescent-point checkpoints make this rare (the
     template-fork protocol already requires quiescence). Detection: a
     freeze-time manifest per `layers/k` (paths + mtimes + sizes), re-scanned
     at each later checkpoint; any post-freeze mutation logs a findings row
     and counts the event.
   - **D3 — no custom guest kernel.** Deployment-shape difference. An
     optional in-guest FC arm is added only if some number is suspected
     placement-sensitive (expected null result: fork/CRIU/overlay costs are
     kernel-local).
   - **D4 — NPD omitted.** No live network in replay (parent requirement
     1); DeltaBox needs it in production, the simulation does not.
   - **D5 — LW classifier.** Default arm: the replay format contains only
     mutating steps (read-only steps were dropped by the converter), so
     every checkpoint takes the std path — conservative against DeltaBox on
     an async-masked metric. Optional annotated arm: carry the dropped
     read-only spans from the raw pi session JSONL as step annotations and
     skip dumps over pure-read windows, reproducing the 62% skip-ratio
     mechanism. Freeze one arm as counted; report the other as sensitivity.
   - **D6 — cross-fork incremental dump chains are off-label for stock
     CRIU.** On refusal the worker falls back to a full dump and logs a
     findings row (negative dump wall time marks the fallback).
   - **D7 — dump/switch serialization.** The paper overlaps the DeltaFS
     ioctl with the CRIU dump window; the sim cannot — stock CRIU cannot
     look up an open fd's mount once the mount is detached
     (`Can't lookup mount` on the dump path), and the remount trick
     detaches the old mount, whereas DeltaFS's in-kernel swap keeps
     demoted layers referenced. The sim therefore runs the fs switch after
     the dump completes, with the driver re-stopped (SIGSTOP/SIGCONT
     around the switch; the driver is parked on the go file, so nothing
     observable changes). Checkpoint totals are ~dump+switch instead of
     ~max(dump, switch) — again only understating DeltaBox.
   - **D8 — slow path is eager, not lazy-pages.** The paper's slow path is
     `criu restore --lazy-pages` (~8 ms cited). On stock 4.1.1 the uffd
     lazy-pages handshake proved flaky under repetition (intermittent
     silent hangs with empty logs), and a hung lazy fault fails loud
     without measuring anything. The sim restores eagerly from the tmpfs
     image dir — slower than the paper's cited slow path, never faster.
   - **Fidelity direction.** D1–D5 can only understate DeltaBox's speed,
     never overstate it: AgentVFS wins against deltabox-sim are
     conservative, and DeltaBox wins (expected on in-VM backtrack latency)
     are credible because they rest on stock-kernel `fork()`.
6. **Arm mapping into the parent evaluation.**
   - A1 atomicity: the orchestrator builds quiesce → dump → fs-switch
     itself — the same pairing-glue finding source as the sibling CRIU
     baselines, with the note that this pairing is as tight as the paper's
     (both rest on the SIGSTOP barrier).
   - A3 granularity: demonstrate `cannot-express` — layer-switch rollback
     is all-or-nothing; one-file restore is an out-of-band copy from
     `layers/k`, and directory branch does not exist.
   - A4 fork economics: measured — template-pool resident RAM and
     N-children aggregate RSS scaling (reproduces their Table 3 shape),
     shared lowers vs N independent workspaces.
   - A5 C/R frequency: the headline neutral-ground comparison (their own
     metric); per-verb distributions with D1 crediting.
   - A6 distribution: `cannot-express` — no content addressing; a
     whole-layer tar transfer is recorded as its cost.
   - A7 durability: kill mid-dump exercises stock CRIU's incremental-chain
     valid-up-to behavior; torn layer dirs refuse loudly.
7. **Result schema.** Unchanged from the parent spec;
   `baseline ∈ {deltabox-sim, deltabox-paper}`; the evidence column carries
   `simulated` vs `paper-cited` per cell.
8. **Non-goals.** No kernel module (S2 rejected: 1.5–3 months for the one
   number the paper already publishes, against the stock-guest story). No
   NPD. No MCTS-selection-coupled GC beyond reachability pruning (that
   coupling is search policy, not sandbox mechanism). No live LLM. No
   changes to AgentVFS machinery — a bug found there gets its own fix
   commit and gate note (parent non-goal).
9. **Parent-spec amendments** (to be applied when this spec is accepted):
   R1 → resolved (no public artifact, verified 2026-08-06); the non-goal
   "no DeltaBox reimplementation" narrows to "no DeltaBox kernel-module
   reimplementation; the userspace mechanism simulation is spec'd at
   `2026-08-06-deltabox-simulation-design.md`"; the baselines table's
   DeltaBox row splits into `deltabox-paper` (cited) and `deltabox-sim`
   (measured, this spec).

## Gate sketch

Component gates first (this spec), budgets frozen pre-run from warmup
evidence, 3 consecutive counted runs + 1 independent verification:

- **G1 — fs backend.** Checkpoint/rollback correctness oracle: whole-tree
  hash per label; rollback restores a byte-identical tree; branch
  isolation. Switch-latency distribution vs lower depth (1…64). Write
  amplification per edit size on ext4 vs XFS+reflink — assertion: the
  contrast direction matches the paper's Fig. 11 (reflink separates on
  large files; metadata efficiency on small).
- **G2 — memory half.** Dump/restore round-trip of the driver process tree
  (shell → python/pytest, per parent R4's dumpability list). Template-fork
  restore latency at benchmark RSS — expectation single-digit ms,
  cross-checked against the paper's Table 3. Slow-path lazy restore. Async-
  warm absorption: residual CoW fault count vs post-restore idle window
  (their Fig. 10 shape).
- **G3 — coupling.** A1-shaped probe: file written at the checkpoint
  boundary; after restore, held-fd read == fresh-open read == expected
  bytes. The D2 detector runs across the full matrix and reports its count
  (expected ≈ 0 at quiescent checkpoints).

Then the parent spec's baseline × instance × shape matrix runs with
`baseline=deltabox-sim`. Regression: the AgentVFS machinery is untouched;
`cargo test -p agentvfs` stands.

## Gate 13 results (2026-08-06, 3/3 counted runs)

Measured on this host (driver RSS ~90 MB, XFS arm skipped — see G1
finding). All restore rows are `simulated` cells; the paper's numbers
stay in `deltabox-paper` (14.57 ms ckpt / 5.14 ms fast / 8.04 ms slow).

- **G1** — rollback oracle byte-identical at depths 0/17/32/63; branch
  isolation both directions; D1-raw switch p50 **10.0 ms** (max 16.3 ms)
  at depth ≤ 64 (budget 20 ms). XFS+reflink arm skip-stamped (no
  XFS-capable mount path without root).
- **G2** — fast restore p50 **14.3 ms** (12.5–24.4 ms; kill + fs switch
  ∥ template fork + register); heap-hash oracle exact on all restores;
  async-warm absorbed **100%** of CoW faults in a 300 ms idle window
  (9,914 → 0; budget ≥ 30%); slow path (D8 eager) **~69 ms**; refreeze
  into the template pool verified.
- **G3** — A1 probe exact (held-fd read == fresh-open read == expected
  bytes across checkpoint + rollback); D2 frozen-layer sweep clean.
- Gate-caught fixes worth remembering: mailbox TOCTOU closed by
  seq-addressed files; template-side SIGCHLD reaping (zombies pin pids
  for clone3 set_tid); no session-leader drivers (session pins struct
  pid → criu EEXIST); dump/switch serialization (D7); eager slow path
  (D8); criu restore is a long-lived companion, not a oneshot.

## Risks / open questions

- criu installation and workload dumpability (parent R4) is shared with the
  sibling CRIU baselines — one confinement list, three findings columns.
- The remount trick needs privileges; the driver's placement (privileged
  container vs host namespace) is frozen at recon and recorded in env.txt.
- Lower-chain depth slows stock overlayfs lookups; DeltaFS shares the
  growth and both prune — if depth effects appear at benchmark scale,
  report them, do not tune them away.
- XFS volume: dedicated vs loop image frozen at recon; loop is stamped if
  used.
- Reading "we simulated DeltaBox" as "we ran DeltaBox" is the standing
  misreading risk — the `simulated` / `paper-cited` cell markers and the
  split baseline names exist to make it structurally impossible.
- Open: the D3 in-guest FC arm, only if a placement-sensitive number
  appears; the D5 annotated arm, if the skip ratio proves to matter in A5.
