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
  Posts `atverb-<seq>.json` at verbs (quiescent point) and waits for
  `go-<seq>.json`. rollback rewinds its pc to `resume_step` and replays.
  Probes: `atomicity-write` (deterministic bytes, fd held open across the
  checkpoint) / `atomicity-verify` (held-fd read == fresh-open == expected,
  Gate 6 shape). Logs `run/steps-log.csv`.
- `harness.py` — runs one (adapter, instance, shape) cell: annotate →
  adapter.prepare → start driver → watcher services verbs → `perop.csv`
  (baseline, instance, shape, seq, verb, latency_us,
  store_bytes_delta, rss_bytes_delta, status).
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

## AgentENV host setup (deferred — needs sudo)

One-time, on this host (kernel 6.17 has `CONFIG_BLK_DEV_UBLK=m`):

```bash
# 1. load the ublk driver
sudo modprobe ublk_drv

# 2. keep AgentENV state off the small root fs
export AENV_HOME_PATH=/mnt/disk/agentenv/home
export AENV_DEPS_PATH=/mnt/disk/agentenv/deps

# 3. one-time root setup (KVM group, ublk device perms, overlaybd config,
#    network sysctls) — binary is already built (cargo build --workspace)
sudo ./target/debug/server --setup-host --runtime-user zzh --runtime-group zzh

# 4. start the API server (auto-provisions firecracker/kernel/overlaybd deps)
cd thirdparty/AgentENV && make start-server
```

Then the fork smoke: create a sandbox from an swebench OCI image (its
resolver converts OCI→overlaybd natively), pause→snapshot, fork 2, verify
children resume. That becomes the agentenv-FC adapter's prepare path.
