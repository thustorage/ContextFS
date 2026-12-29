<p align="center">
  <img src="https://github.com/thustorage/ContextFS/raw/main/docs/agentvfs-logo.svg" alt="AgentVFS" width="400">
</p>

<p align="center"><strong>Checkpoint &amp; Rollback · Per-Agent Branch Views · Pluggable Telemetry</strong></p>

<p align="center">A checkpointable, branchable, and content-addressed FUSE filesystem for AI agents.</p>

## What you get

| Feature | Description |
|---------|-------------|
| ⏪&nbsp;**Checkpoint&nbsp;&amp;&nbsp;Rollback** | Snapshot the working tree and roll back to any prior checkpoint |
| 🌿&nbsp;**Per&#8209;Agent&nbsp;Branches** | Linux cgroup v2 routing or separate macOS / Windows mounts over one object store, with three-way merge |
| 🔗&nbsp;**Content&#8209;Addressed&nbsp;Store** | blake3-hashed objects deduplicate across checkpoints and branches — near-zero-cost snapshots |
| 🛰️&nbsp;**Pluggable&nbsp;Telemetry** | NDJSON audit via eBPF / fanotify / ptrace / `LD_PRELOAD`; Wasm or Lua to filter and verdict |
| 🖥️&nbsp;**Cross&#8209;Platform** | libfuse3 (Linux), fuse-t (macOS), WinFsp (Windows) |
| 🤖&nbsp;**Agent&#8209;CLI&nbsp;Skills** | `agentvfs-quickstart` mounts a project and installs a Skill for Claude Code / Codex to checkpoint and roll back |

## Install

```bash
# Linux / macOS
curl -fsSL https://raw.githubusercontent.com/thustorage/ContextFS/main/install.sh | sh

# Windows (PowerShell)
iwr -useb https://raw.githubusercontent.com/thustorage/ContextFS/main/install.ps1 | iex
```

The Linux prebuilt needs glibc ≥ 2.35 (Debian 12, Ubuntu 22.04+, RHEL 9+). The daemon needs a FUSE runtime: `sudo apt install libfuse3-3` (Linux), `brew install --cask macos-fuse-t/cask/fuse-t` (macOS), or [WinFsp 2.0+](https://winfsp.dev) (Windows). Older distros or anything else: see **Build from source** below.

## Mount a project

```bash
# Linux / macOS
agentvfs-quickstart /path/to/project
# prints `mount=<path>` and a `cd <path> && claude` (or `codex`) hint
```

```powershell
# Windows
agentvfs.exe --source C:\some\dir --mountpoint Z:
agentvfs-ctl.exe --sock \\.\pipe\agentvfs-<hash> checkpoint baseline
```

## Independent branch mounts on macOS and Windows

Run one daemon with a main volume and one `--branch-mount name=path` per
agent. Give each agent its own mount as its working directory. The source,
store and all mount points must be disjoint, except for the default store
inside the source. One daemon owns the store until it exits.

On macOS, create empty directories first.

```bash
mkdir -p /tmp/avfs/{main,alice,bob}
agentvfs --source "$HOME/project" --store "$HOME/project.cas" \
  --mountpoint /tmp/avfs/main --sock /tmp/avfs.sock \
  --branch-mount alice=/tmp/avfs/alice --branch-mount bob=/tmp/avfs/bob
```

On Windows, use unused drive letters or paths to new directories under an
existing NTFS parent. WinFsp creates the directory mount points.

```powershell
agentvfs.exe --source C:\project --store C:\project.cas `
  --mountpoint C:\work\main --pipe \\.\pipe\avfs `
  --branch-mount alice=C:\work\alice --branch-mount bob=C:\work\bob
```

From a second terminal, use the same commands on either system. Substitute
`\\.\pipe\avfs` for `/tmp/avfs.sock` on Windows.

```bash
agentvfs-ctl --sock /tmp/avfs.sock checkpoint saved --branch alice
agentvfs-ctl --sock /tmp/avfs.sock rollback saved --branch alice
agentvfs-ctl --sock /tmp/avfs.sock export --branch alice --dry-run
agentvfs-ctl --sock /tmp/avfs.sock export --branch alice
```

- A new store imports the source once. New branches start at main. Existing
  branches resume their last checkpoint. Checkpoint before stopping. Restart
  with a new mount list to add or remove volumes. Mounted branches cannot
  be deleted. A mount failure shuts down the group.
- Export compares the branch, its export baseline and the live source. The
  first baseline is main at first multi-volume startup. Each successful export
  advances that branch's baseline. A dry run checks for conflicts and reports
  the changed path count without modifying source files or advancing refs.
  An actual export checkpoints the branch and applies additions, edits and
  deletions. Other branches and the main mount remain independent.
- Keep other source writers idle during export. Files are staged with best-effort
  rollback on I/O errors. A power loss can interrupt a multi-file update.
  Inspect any leftover `.agentvfs-export-*` directory before retrying.
  POSIX ACLs, extended attributes, hard-link identity and directory mode
  changes are outside the export contract.
- Mounts isolate file views. A process with access to a sibling directory,
  the source or the control endpoint can still use it. Apply OS permissions
  or a separate sandbox when running untrusted code.

## Driving the daemon directly

```bash
agentvfs workspace init my-task --from /path/to/project
agentvfs workspace start my-task
agentvfs workspace checkpoint my-task before-refactor
# ... agent makes changes ...
agentvfs workspace rollback my-task before-refactor
agentvfs workspace stop my-task
```

## How it works

```
agent process
   │  read/write
   ▼
FUSE / WinFsp / fuse-t  ──►  WorkingTree (in-memory, COW)  ──►  ObjectStore (blake3 CAS)
                                                            ▲
                                              checkpoint /  │  rollback
                                                            │
                                              control socket│ ─► agentvfs-ctl
                                                            │
                                              optional eBPF │ ─► NDJSON audit log
```

## Platform support

| Feature | Linux | macOS | Windows |
|---|:---:|:---:|:---:|
| Prebuilt installer | ✅ x86_64 (glibc ≥ 2.35) | ✅ arm64 + x86_64 | ⚠️ no `agentvfs-quickstart` |
| Checkpoint &amp; Rollback | ✅ | ✅ | ✅ |
| Content-Addressed Store | ✅ | ✅ | ✅ |
| Per-Agent Branches | cgroup v2 | fuse-t volumes | WinFsp volumes |
| Pluggable Telemetry | ✅ | Coming soon | Coming soon |
| `agentvfs workspace` CLI | ✅ | ✅ | Coming soon |

## Build from source

Use this path for Linux distros below glibc 2.35, to enable eBPF telemetry, or to contribute.

```bash
# Linux (Debian/Ubuntu)
sudo apt install build-essential cmake libfuse3-dev pkg-config \
                 clang libbpf-dev linux-tools-generic
cmake -B build && cmake --build build -j
sudo cmake --install build
./start.sh /path/to/project
# eBPF telemetry is on by default; -DAGENTVFS_EBPF=OFF to skip.
```

```bash
# Linux (openEuler)
sudo dnf install -y cmake clang fuse3-devel bpftool libbpf-devel
cmake -B build && cmake --build build -j
sudo cmake --install build
./start.sh /path/to/project
# eBPF telemetry is on by default; -DAGENTVFS_EBPF=OFF to skip.
```

```bash
# macOS
brew install --cask macos-fuse-t/cask/fuse-t
cmake -B build -DAGENTVFS_EBPF=OFF -DAGENTVFS_FUSE_T=ON
cmake --build build -j
./build/agentvfs --source ~/some-dir --mountpoint /tmp/agentvfs-mnt &
./build/agentvfs-ctl --sock /tmp/agentvfs-<hash>.sock checkpoint baseline
```

```powershell
# Windows — requires WinFsp 2.0+ from https://winfsp.dev,
# and MSVC v141 (Visual Studio 2017 15.3) or newer for /arch:AVX512
# codegen on the BLAKE3 SIMD path (current VS releases all qualify).
cmake -B build -DAGENTVFS_EBPF=OFF -DAGENTVFS_WINFSP=ON
cmake --build build --config Release -j
.\build\Release\agentvfs.exe --source C:\some\dir --mountpoint Z:
.\build\Release\agentvfs-ctl.exe --sock \\.\pipe\agentvfs-<hash> checkpoint baseline
```

### Self-hosting: build inside a ContextFS mount

ContextFS can build and install itself from within its own FUSE mount,
giving every checkout a self-contained build environment with checkpoint
and rollback for development experimentation.

Pass `--allow-root` to `agentvfs workspace start` (or `agentvfs workspace init`)
when root needs to access the FUSE mount — required for
`sudo cmake --install build` to write to system paths from inside the mount
(needs `user_allow_other` in `/etc/fuse.conf`, already set by the prebuilt
installer). The setting is persisted in `workspace.json` for subsequent starts.

```bash
# 1. Build and install agentvfs normally first
cd path/to/ContextFS
cmake -B build -DAGENTVFS_EBPF=OFF && cmake --build build -j
sudo cmake --install build

# 2. Start a workspace with allow_root on the source tree itself
agentvfs workspace init selfhost --from $(pwd) --allow-root
agentvfs workspace start selfhost --allow-root
# or via start.sh (pass --allow-root after workspace args):
#   ./start.sh path/to/ContextFS
#   agentvfs workspace start selfhost --allow-root

# 3. Rebuild and install from inside the mount
cd /run/user/$(id -u)/agentvfs/selfhost/mount
rm -rf build   # fresh build dir inside the FUSE mount
cmake -B build -DAGENTVFS_EBPF=OFF
cmake --build build -j
sudo cmake --install build    # allow_root enables sudo access
```

### Cooperative Runtime Snapshots

AgentVFS can couple a filesystem checkpoint with a live process template for
programs launched with `agentvfs-run` and linked with the AgentVFS runtime
client. This is not CRIU and it is not arbitrary PID rollback: the runtime must
call `agentvfs_runtime_boundary()` at a quiescent point. At that boundary
AgentVFS checkpoints the branch, the runtime forks a parked template, and
`agentvfs-ctl runtime restore <union-state-id>` restores the branch plus a new
active generation forked from the template.

Only `agentvfs-run` registers cooperative runtimes; `agentvfs-ctl runtime create`
is intentionally unsupported because lifecycle messages carry a launcher-issued
control token and are bound to Unix-domain peer credentials. Live template
memory is not crash durable and is lost if the template, daemon, or host dies.
The CAS union state remains inspectable, but restore eligibility degrades to
filesystem-only when the live template is gone. Descendant processes are not
memory-cloned; they are tracked only as a process group for status and
retirement. During restore, AgentVFS promotes the restored generation only after
it reports ready, then force-retires the old frozen active process group so the
restore path does not wait on graceful shutdown for a process that cannot run.
External resources such as sockets and devices are recorded as warnings in the
union state rather than claimed as restored.

### Agent State Journal

AgentVFS stores semantic agent continuation state as CAS-backed records. These
records capture session, execution, tool-call, filesystem-link, runtime-resource,
external-handle, and runtime-snapshot metadata. They are not process-memory
snapshots; live process restoration remains the cooperative `agentvfs-run`
runtime path.

Use `agentvfs-ctl state append` to publish a state, `state describe` or
`state latest` to inspect it, and `state restore` to restore semantic state,
filesystem state, or a linked runtime snapshot when available.

Only synced states advance `state latest`. If a state references a large CAS
payload, AgentVFS fsyncs the payload and state blobs before publishing the
latest ref.

## License

Licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE).
