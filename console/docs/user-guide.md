# AgentVFS Web Console User Guide

Local web console: browse / edit workspace mount directories, take checkpoints, roll back, fork the filesystem (branch), view daemon status, and run GC.

Code location: `console/` in this repo (Vite + React + Hono).

- UI: http://127.0.0.1:5173
- API: http://127.0.0.1:8787 (Vite proxies `/api` to it)

---

## 1. Running the web UI

### 1.1 Requirements

- Node.js ≥ 18
- The `explore` branch of this repo
- **Live mode** also needs compiled `agentvfs` / `agentvfs-ctl` binaries (from the same build, e.g. `build/agentvfs`)

### 1.2 Install dependencies

```bash
cd console
npm install
```

### 1.3 Mock mode (no real daemon)

When you don't have `agentvfs`, or just want to look at the UI first:

```bash
cd console
MOCK=1 npm run dev
```

Open http://127.0.0.1:5173 in a browser. The badge in the bottom-left shows **MOCK**, and two fake workspaces, `demo` / `my-task`, are provided.

If `MOCK` is not set but no working `agentvfs workspace list` is found on PATH, the server automatically falls back to MOCK.

### 1.4 Live mode (against the local AgentVFS)

Make sure the binaries are available first, then start the console (without `MOCK=1`):

```bash
export PATH="$HOME/.local/bin:$PATH"
# If not using PATH, point at them explicitly:
# export AGENTVFS_BIN=/path/to/agentvfs
# export AGENTVFS_CTL=/path/to/agentvfs-ctl

cd console
unset MOCK
npm run dev
```

The bottom-left badge should show **LIVE**. The console resolves the real path of `agentvfs` and prefers the `agentvfs-ctl` from the **same directory**.

You need at least one workspace. If there isn't one, initialize and start one in another terminal:

```bash
agentvfs workspace init cli-demo --from /path/to/project
agentvfs workspace start cli-demo
agentvfs workspace list
```

`workspace start` can also be done by clicking **Start** in the web UI's top bar.

### 1.5 Environment variables

| Variable | Meaning |
|------|------|
| `MOCK=1` | Force fake data |
| `AGENTVFS_BIN` | Path to `agentvfs`, default `agentvfs` |
| `AGENTVFS_CTL` | Path to `agentvfs-ctl`; if unset, uses the one next to `agentvfs` |
| `AGENTVFS_ROOT` | Workspace root, default `$XDG_RUNTIME_DIR/agentvfs` |
| `PORT` | API port, default `8787` |

To stop: `Ctrl+C` in the terminal running `npm run dev`.

---

## 2. Using the UI

Light layout: navigation on the left, workspace actions in the top bar, page content in the middle. The URL carries `?ws=<name>` for the currently selected workspace.

### 2.1 Select a workspace first

1. Open **Workspaces**.
2. Check Name / Status / Mount.
3. Click **Open** on that row to enter Files and select the workspace.

From then on, all top-bar buttons and Files / Snapshots / Branches / Status operate on that selection.

Status meanings:

- **started**: daemon is running; you can browse files, checkpoint, fork, GC
- **stopped**: click **Start** in the top bar first
- **stale**: daemon is gone; click **Start** once more to recover

### 2.2 Top-bar buttons

Once a workspace is selected and **started**:

| Button | Effect |
|------|------|
| Refresh icon | Re-fetch the list and current status |
| **Start** / **Stop** | Start or stop the daemon |
| **Fork** | Immediately `branch create` a `fork-<timestamp>` from the current branch and jump to Branches |
| **Checkpoint** | Opens a dialog; enter a label to snapshot the workspace |
| **Rollback** | Opens a dialog; enter a label or commit hash. **Discards un-checkpointed changes** — confirmation required |

### 2.3 Files

1. Click folders in the left directory tree to enter them; click a file to preview.
2. Type a file name in the top search box and press Enter to search by name (up to ~200 results).
3. **Text**: editable on the right; click **Save** to write back to the mount (i.e. into the AgentVFS workspace).
4. **Images**: preview only; other binaries just show their type and can't be edited in the web UI.

If you want to keep a version after editing, use **Checkpoint** in the top bar.

### 2.4 Snapshots

Lists the first-parent history from `agentvfs workspace log` (older binaries fall back to the local `history.json`). The current HEAD is marked.

Click **Rollback to this** on an entry and confirm to return the workspace to that checkpoint. The button is greyed out on the current HEAD row.

### 2.5 Branches (filesystem forks)

These are **same-host COW file branches** (`agentvfs-ctl branch`), not Firecracker microVM forks.

- **Fork**: one-click creation of a `fork-…` from the current branch
- Per-row **Fork** in the table: fork again from that row's branch
- **New branch**: fill in a name and `--from` yourself
- **Merge**: merges source into the target; conflicting paths are listed, not auto-resolved
- **Delete**: can't delete `main` or the current branch

Fork only creates a new branch view; it does **not** switch the default FUSE mount to the new branch. What you see in Files is still the content on the current mount.

### 2.6 Status (status & GC)

Shown when started:

- RSS, dirty buffers, branch / commit, eBPF, policy, telemetry
- Per-branch memory table
- Telemetry backends (usually empty)
- **GC**: **Dry-run** is checked by default and only counts the objects that would be marked/swept. Uncheck it and click sweep — a second confirmation appears — to actually delete unreachable CAS objects

`keep_last`, `keep_label` correspond to the retention policy of `gc.run`.

---

## 3. CLI equivalents (Live)

Commands behind the web buttons (`SOCK` comes from `socket=` in `agentvfs workspace status <name>`):

```bash
agentvfs workspace list
agentvfs workspace start <name>
agentvfs workspace stop <name>
agentvfs workspace checkpoint <name> <label>
agentvfs workspace rollback <name> <label-or-hash>
agentvfs workspace log <name>

agentvfs-ctl --json --sock "$SOCK" branch list
agentvfs-ctl --json --sock "$SOCK" branch create fork-demo --from main
agentvfs-ctl --json --sock "$SOCK" raw stats.memory
agentvfs-ctl --json --sock "$SOCK" raw 'gc.run dry_run=1 keep_last=3'
```

---

## 4. Out of scope for this console

- Firecracker / cross-host VM fork (use the repo's gate scripts `scripts/gate9c-firecracker.sh`, `gate9e-fc-crosshost.sh`, etc.)
- Monaco editor, login/auth, visual policy editing (policy can still be installed with `agentvfs-ctl policy install`)

---

## 5. Troubleshooting

**Bottom-left badge stuck on MOCK**
`agentvfs` wasn't found, or the server was started with `MOCK=1`. Check `which agentvfs`, `unset MOCK`, and restart `npm run dev`.

**Branches / GC / save fail with "workspace is not running"**
Start it first. These APIs need the control socket, which is unavailable while stopped.

**Snapshots empty or no HEAD**
Live mode needs an `agentvfs` build that provides `workspace log` / `head=` in `status` (already included on this `explore` branch). Rebuild and point the console at that binary.

**Forked, but Files didn't change**
Expected: a fork is a new branch reference; the default mount stays on the original branch.
