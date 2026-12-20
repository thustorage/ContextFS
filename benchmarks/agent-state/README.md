# agent-state — baselines evaluation harness (adapter phase)

Home of the R3 evaluation's replay harness (parent spec
`docs/superpowers/specs/2026-08-06-agentvfs-agent-state-baselines-design.md`).

## Pieces

- `annotate.py` — frozen trajectory + shape (linear / fanout / reset) →
  annotated JSONL with `checkpoint` / `fork N` / `rollback` verbs and A1
  atomicity probe steps injected at step boundaries.
- `replay_driver.py` — the in-sandbox driver. Replays
  think/exec/write/edit deterministically (network-off; pip/apt resolve
  from `mirror/` via `PIP_NO_INDEX`/`PIP_FIND_LINKS`/`HF_DATASETS_OFFLINE`).
  Uses serial `ATVERB`/`GO` lines for FC and `atverb-<seq>.json` /
  `go-<seq>.json` files for the other adapters. rollback rewinds its pc to
  `resume_step` and replays.
  Probes: `atomicity-write` (deterministic bytes, fd held open across the
  checkpoint) / `atomicity-verify` (held-fd read == fresh-open == expected,
  Gate 6 shape). Logs `run/steps-log.csv`.
- `harness.py` — runs one (adapter, instance, shape) cell: annotate →
  adapter.prepare → start driver → Rust Runtime `guest_run` for agentvfs-FC,
  or the compatibility watcher for legacy adapters → `perop.csv` (baseline,
  instance, shape, seq, verb, latency_us, store_bytes_delta, rss_bytes_delta,
  status). `AGENTVFS_RUNTIME=legacy` selects the old Python FC orchestration.
- `mirror/` — R6 offline package mirror (`build-mirror.sh`, re-runnable).
- Adapters (one verb set: `prepare / start_driver / at_verb / wait_done /
  teardown`):
  - `null` — no state capture; A0 control row (fork = cannot-express).
  - git-worktree+CRIU, branchfs+CRIU — shared GSD-sim orchestrator
    (`baselines/deltabox-sim/`), fs backend slot (next).
  - deltabox-sim — DeltaFS-sim overlay backend on the same CRIU
    machinery (`adapters_deltabox.py`; no template pool on the stock
    replay driver — rollbacks are the D8-eager slow path).
  - agentvfs-FC, agentenv-FC — VM baselines (agentenv-FC: AgentENV
    snapshot/fork API + envd file/exec channel, `adapters_agentenv.py`).

## Smoke

```bash
python3 harness.py --adapter null --instance pytest-dev__pytest-5631 --shape linear
```

## Cumulative store mode (metric: cumulative storage overhead)

`--cumulative` on harness.py, or `AS_CUMULATIVE=1` (either enables; default
OFF). Every cell of the run then stores into ONE shared store base per arm
and the store is never cleaned between cells/instances — sandboxes and
containers still tear down on their own lifecycle; only the storage
persists. After every verb and every instance the harness appends a
`du`-style sample (lstat apparent bytes) to `<out-dir>/cumulative.csv`:

```
arm,instance,shape,seq,verb,total_store_bytes,fs_store_bytes,mem_store_bytes,split_note
```

and rewrites `<out-dir>/cumulative-summary.json` + a console block: per arm
the final total, per-instance increments (instance-end rows), and the dedup
ratio = Σ standalone per-instance footprints / shared total, where the
standalone footprint is the perop `store_bytes_delta` sum of the same run's
cells (per-arm semantics as recorded — see the summary's note).

Per-arm store layout under the base:

- `agentvfs-fc` — ONE pack store (`<base>/agentvfs-fc/store`): cells open
  it RW in turn (the rollback-respawn pattern), chunks dedup across
  instances; each cell mounts a fresh branch (`cum-…`) so it never rebuilds
  the previous cell's tree. Split: `data.pack` (fs) vs `mem.pack` (mem).
- `agentenv-fc` — the server-global `SNAP_STORES` (nothing to relocate,
  both summed); cumulative teardown skips the template DELETEs. Split:
  layer repo + runtime `rootfs` (fs) vs runtime `memory` (mem).
- `git-criu` / `branchfs-criu` / `deltabox-sim` — per-cell dirs under
  `<base>/<arm>/` holding that cell's criu-images + fs store (git repos /
  branchfs stores / deltafs stacks). Per-cell, not per-instance: a fresh
  cell must start from clean logical state (shared label dirs would
  collide; a shared repo would leak the previous cell's commits) — the
  bytes still accumulate under the base. Split: fs store vs criu dumps.
- `null` — the control arm's dir stays empty (rows prove the plumbing).

The base itself: `AS_CUMULATIVE_STORE=<dir>` verbatim when set; otherwise a
stamped default under `/mnt/disk/agentstate/cumulative-store`, minted once
per out-dir via the `<out-dir>/cumulative-store.json` marker so consecutive
invocations join the same run (fresh run = new out-dir, explicit
`AS_CUMULATIVE_STORE`, or remove the marker).

## AgentENV host setup (deferred — needs sudo)

One-time, on this host (kernel 6.17 has `CONFIG_BLK_DEV_UBLK=m`):

```bash
# 1. load the ublk driver
sudo modprobe ublk_drv

# 2. keep AgentENV state off the small root fs
export AENV_HOME_PATH=/mnt/disk/agentenv/home
export AENV_DEPS_PATH=/mnt/disk/agentenv/deps

# 2b. the harness adapters hardcode this key (adapters_agentenv.py API_KEY);
#     without AENV_API_KEY the server generates a random managed key into
#     $AENV_HOME/secrets/api-key and every adapter call 401s
export AENV_API_KEY=agentstate-swe-bench-retest-2026

# 3. one-time root setup (KVM group, ublk device perms, overlaybd config,
#    network sysctls) — binary is already built (make release)
sudo ./target/release/server --setup-host --runtime-user zzh --runtime-group zzh

# 4. start the API server (auto-provisions firecracker/kernel/overlaybd deps)
cd thirdparty/AgentENV && make start-server-release
```

Then the fork smoke: create a sandbox from an swebench OCI image (its
resolver converts OCI→overlaybd natively), pause→snapshot, fork 2, verify
children resume. That becomes the agentenv-FC adapter's prepare path.
