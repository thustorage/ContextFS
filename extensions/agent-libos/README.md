# agentvfs ↔ Agent-libOS integration harness

End-to-end drivers for the [Agent-libOS](https://github.com/yingqi-z20/Agent-libOS)
integration, living on the ContextFS side because they need the real `agentvfs`
binary and a FUSE runtime. The trusted Runtime Module that Agent-libOS consumes
has no such dependency and is developed upstream at
`thirdparty/Agent-libOS/modules/agentvfs/` (with tests in
`thirdparty/Agent-libOS/tests/security/test_agentvfs_module.py`, exercised via a
fake control daemon — no FUSE needed).

| File | Role |
|---|---|
| `adapter.py` | `AgentVfsWorkspace`: workspace lifecycle (`agentvfs workspace init/start/stop`) + typed client for the daemon's newline-delimited JSON control socket (`status` / `checkpoint` / `rollback`). |
| `demo.py` | Substrate-level proof: `Runtime.open(substrate=LocalResourceProviderSubstrate(mount))` with **no module**, capability-gated libOS FS primitives on the mount, paired agentvfs+libOS checkpoint and paired restore (both planes). |
| `smoke_module.py` | Module-level smoke: real daemon + trusted `agentvfs-agent:v0` module, tools driven through `runtime.tools.call`, including an unprivileged-process denial. |
| `smoke_paired.py` | Paired-mode smoke: `pair_libos` checkpoint/rollback via the tools, `pending_host_restore` handoff, Host completes the libOS restore. |

## Prerequisites

- agentvfs built at `build/agentvfs` (or `agentvfs` on `PATH`, or set
  `AGENTVFS_BIN`), `/dev/fuse` accessible.
- Agent-libOS checked out at `thirdparty/Agent-libOS` with `uv sync --frozen`
  (override the location with `AGENT_LIBOS_REPO`).

## Run

From the Agent-libOS checkout (so `agent_libos` resolves in the uv environment):

```bash
cd thirdparty/Agent-libOS
uv run python ../../extensions/agent-libos/demo.py
uv run python ../../extensions/agent-libos/smoke_module.py
uv run python ../../extensions/agent-libos/smoke_paired.py
```

Each script prints one `PASS` line per stage, exits non-zero on failure, and
cleans up its workspace, mounts, and temp dirs.
