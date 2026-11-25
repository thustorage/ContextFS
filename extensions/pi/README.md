# pi-agentvfs-rewind

Checkpoint/rewind extension for the [Pi coding agent](https://github.com/earendil-works/pi-coding-agent), backed by [ContextFS](https://github.com/thustorage/ContextFS) `agentvfs` daemon.

## What it does

- Automatically creates **checkpoints** on the ContextFS FUSE mount at the end of every model turn that had mutating tools (`write`, `edit`, `bash`).
- Integrates with Pi's native **`/tree`** command so conversation-tree navigation restores the matching agentvfs checkpoint before Pi switches branches.
- Provides a **`/agentvfs`** command for status, manual checkpoints, direct rewind, and toggling `/tree` integration.
- Keeps **`/rewind`** as a compatibility command to browse checkpoints and roll the agentvfs workspace back without navigating the Pi conversation.
- Persists checkpoint metadata under the user's state directory so resumed Pi sessions can show checkpoints from before exit.
- Maintains an **undo stack** so you can undo a rewind itself.
- Keeps **fork** and **tree navigation** aligned with the matching agentvfs checkpoint; it does not offer a "keep current files" mode.

## Requirements

- Node.js 22.15 or newer is required for the extension and its test loader.

1. For the repo backend: `agentvfs-repo` must be running on your workspace store.
   For the legacy backend: the `agentvfs` FUSE daemon and `agentvfs-ctl` are required.
2. `AGENTVFS_BACKEND` selects `auto` (default), `repo`, or `legacy`. Auto probes
   `agentvfs-repo` first and otherwise keeps the legacy FUSE path.
3. `AGENTVFS_SOCK` should point to the daemon's control socket. The extension
   can fall back to scanning `/tmp/agentvfs-*.sock`, but an explicit socket is
   safer when more than one daemon may be running.
4. Set `AGENTVFS_REPO_BIN` when `agentvfs-repo` is not on `$PATH`.

The repo backend uses an ordinary host directory, not a FUSE mount. On first
use the extension atomically bootstraps `.agentvfs/workspace.json`; existing
files are harvested, not overwritten. Empty roots use the authority-native
`workspace-create`, which materializes content and writes metadata as one
operation rather than leaving a refresh window. Attach failures never trigger
an implicit refresh. Existing metadata is discovered by walking from cwd to the workspace
root; set `PI_AGENTVFS_WORKSPACE_ROOT` to override that discovery.

## Usage

### Repo backend (no FUSE)

```bash
export AGENTVFS_REPO_BIN=/path/to/agentvfs-repo
export AGENTVFS_SOCK=/tmp/pi-agentvfs.sock
export AGENTVFS_BACKEND=repo

"$AGENTVFS_REPO_BIN" serve --store /path/to/store --socket "$AGENTVFS_SOCK" &
cd /path/to/project
"$AGENTVFS_REPO_BIN" --socket "$AGENTVFS_SOCK" ping
"$AGENTVFS_REPO_BIN" --socket "$AGENTVFS_SOCK" \
  -e /path/to/extensions/pi/src/index.ts
```

The extension attaches or bootstraps the project workspace itself. New agent
workspaces are materialized only when their directory starts empty, so fork
contents are present without discarding existing edits. If `main` already has a
head, an unrelated nonempty directory is rejected instead of replacing that
history; use a separate store or an empty directory. Do not start a second
authority on the same store while the first is alive. After authority restart,
the extension revalidates the workspace slot and reattaches as needed; a stale
directory requires the explicit `workspace-attach --allow-stale` followed by
`refresh`, which is the documented discard path.

Use auto mode to keep the old FUSE backend as a fallback:

```bash
export AGENTVFS_BACKEND=auto
```

### Legacy FUSE backend

Mount your project with agentvfs

Pick stable paths for the mount and control socket:

```bash
export AGENTVFS_MOUNT=/tmp/agentvfs-mnt
export AGENTVFS_SOCK=/tmp/pi-agentvfs.sock

agentvfs \
  --source ~/workspace/ContextFS/ \
  --mountpoint "$AGENTVFS_MOUNT" \
  --control-sock "$AGENTVFS_SOCK" \
  --telemetry=none
```

Run the daemon in the foreground while testing. If you start it in another
terminal or background it with `&`, keep the same `AGENTVFS_SOCK` value for Pi.

### Install the extension in Pi

```bash
pi install github.com/thustorage/ContextFS/extensions/pi
```

Start Pi from inside the AgentVFS mount and pass the socket explicitly:

```bash
cd "$AGENTVFS_MOUNT"
AGENTVFS_SOCK="$AGENTVFS_SOCK" pi
```

Or during extension development:

```bash
cd "$AGENTVFS_MOUNT"
AGENTVFS_SOCK="$AGENTVFS_SOCK" \
  pi -e ~/workspace/ContextFS/extensions/pi/src/index.ts
```

Pi must run with its `cwd` inside the agentvfs mount. Running Pi from the original `--source` directory bypasses FUSE, so `agentvfs-ctl rollback` cannot restore those files.

### Pi commands

Use Pi's native tree view for normal time travel and workspace rollback:

```text
/tree
```

When you select a previous node in `/tree`, the extension restores the
workspace to the nearest matching AgentVFS checkpoint before Pi switches to
that conversation node. In normal use, `/tree` is the rewind UI: it rolls back
both the conversation branch and the files together.

For direct AgentVFS operations:

```text
/agentvfs status
/agentvfs checkpoint before-refactor
/agentvfs rewind
/agentvfs tree off
/agentvfs tree on
/agentvfs watch 30000
/agentvfs fan-in agents/a/main my-operation-id
```

`/rewind` remains available as an alias for direct filesystem rewind when you do
not want to navigate the Pi conversation tree.

For resumable multi-agent integration, the Python SDK's
`IntegrationCoordinator` adds watch resync, custom conflict assignment, and
`fan-in-continue`. A resolver writes new content in a separate host workspace;
`merge-resolve --resolution workspace --workspace <slot>` publishes that
content as one merge commit rather than selecting a side. A stale host target
must be detached or explicitly refreshed before continue; an API-only
integration slot can carry the operation while the host directory remains
stale until its explicit refresh.

### Manual checkpoint / rollback

The extension handles checkpoints automatically, but you can also drive the daemon directly:

```bash
# Create a checkpoint
agentvfs-ctl --sock "$AGENTVFS_SOCK" checkpoint before-refactor

# Roll back
agentvfs-ctl --sock "$AGENTVFS_SOCK" rollback before-refactor

# View status
agentvfs-ctl --sock "$AGENTVFS_SOCK" status
```

Repo `reset` moves the ref before materialization. If materialization fails,
the ref may already have moved; the error includes the actual head. Use
`status --workspace <id>` rather than assuming that a failed reset changed
nothing.

## Architecture

```
┌─────────────┐    tool events     ┌──────────────────┐
│  Pi agent   │ ─────────────────► │ pi-agentvfs-     │
│  (extension)│                    │ rewind           │
└─────────────┘                    └────────┬─────────┘
       ▲                                    │ commit/reset/watch/fan-in/continue
       │ select & restore                   │ via Unix socket
       └────────────────────────────────────┘
                              ┌─────────────┴─────────────┐
                              │ agentvfs-repo authority   │
                              │ or legacy FUSE daemon     │
                              └───────────────────────────┘
```

## Files

| File | Purpose |
|------|---------|
| `src/index.ts` | Extension entry point — event listeners |
| `src/core.ts` | `agentvfs-ctl` wrapper, socket discovery |
| `src/repo_backend.ts` | `agentvfs-repo` client, workspace bootstrap, commit/reset/watch/fan-in/continue/custom resolve |
| `src/state.ts` | Shared mutable state |
| `src/commands.ts` | `/rewind`, `/agentvfs`, and fork/tree workspace alignment handlers |
| `src/ui.ts` | Footer status updates |

## License

Apache-2.0 — see the top-level [LICENSE](../LICENSE) in the ContextFS repository.
