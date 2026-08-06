# deltabox-sim — mechanism-faithful userspace simulation of DeltaBox

Simulates [DeltaBox](https://arxiv.org/abs/2605.22781) (no public artifact;
spec: `docs/superpowers/specs/2026-08-06-deltabox-simulation-design.md`)
with stock components, for the agent-state baselines evaluation
(`docs/superpowers/specs/2026-08-06-agentvfs-agent-state-baselines-design.md`).

- `overlay_backend.py` — **DeltaFS-sim**: checkpoint = freeze the overlayfs
  upper into a read-only lower + fresh mount + `umount -l` + `mount --move`;
  rollback = reassemble the snapshot's layer stack. O(1) metadata, no data
  copies on the state path. Freeze manifests power the D2 stale-fd detector.
- `orchestrator.py` — **GSD-sim**: coupled checkpoint/rollback protocol,
  bounded LRU template pool, fanout (Topology A: per-child private upper
  over the shared stack), perop/findings CSVs in the parent spec's schema.
- `driver.py` — the "agent" process: single-threaded, synthetic heap,
  self-forks at quiescent points (parent freezes as template, child stays
  active); templates park on signals and fork new children on restore /
  fanout go files. Control channel is file+signal only, so stock CRIU
  dumps the tree with no `--external` workarounds.
- `criu_worker.py` — **DeltaCR-sim** dump/restore: stock CRIU incremental
  dumps (`--track-mem --prev-images-dir --leave-running`) to tmpfs;
  slow-path `lazy-pages` restore. Absent criu ⇒ arms skip loudly.
- `async_warm.py` — GSD-side thread pre-paying post-fork CoW faults via
  `/proc/<pid>/mem` byte touch, pinned off the agent's CPU.
- `gate.py` + `../../scripts/gate13-deltabox-sim.sh` — component gates
  G1 (fs backend), G2 (memory half), G3 (coupling).

## Deviations from the paper (stamped in the spec, item 5)

D1 layer switch = remount+move (measured), paper's 1.66 ms kernel ioctl
cited separately; D2 pre-checkpoint open fds write into the detached old
upper (detected via freeze manifests); D3 no custom guest kernel; D4 no
NPD (replay has no live network); D5 replay format carries mutating steps
only (std checkpoint path); D6 cross-fork incremental dump chains are
off-label for stock CRIU — on refusal the worker falls back to a full
dump and logs a findings row; D7 the fs switch cannot overlap the dump
(stock CRIU can't resolve an open fd through a detached mount), so the
sim switches after the dump with the driver re-stopped — checkpoint
totals are dump+switch rather than max(dump, switch); D8 the slow path
restores eagerly (stock lazy-pages' uffd handshake flaked under
repetition) — slower than the paper's cited 8 ms, never faster. Every
deviation can only understate DeltaBox's speed, never overstate it.

## Runtime

Privileged Docker image `deltabox-sim:questing` (Ubuntu questing base;
criu 4.1.1 + python3.13 installed from host-fetched debs — container
egress is restricted on this host, and Ubuntu noble dropped the criu
package while bookworm's 3.17 predates the host's 6.17 kernel vdso
layout). Build context assembled by the gate script under
`/mnt/disk/tmp/dbsim-build`; debs are never committed to the repo.

Run: `scripts/gate13-deltabox-sim.sh [runs]` (default 3 counted runs).
