# AgentVFS Web Console

Local web UI: browse and edit workspace mounts, checkpoint / rollback, filesystem fork, daemon status, and GC.

**Full usage guide (how to run, how to click through the UI):** [docs/user-guide.md](docs/user-guide.md)

## Quick start

```bash
cd console          # from the repo root
npm install
MOCK=1 npm run dev  # UI only
```

Open http://127.0.0.1:5173 in a browser.

Against the local daemon:

```bash
export PATH="$HOME/.local/bin:$PATH"
unset MOCK
npm run dev
```

**LIVE** in the bottom-left means connected to the real thing; **MOCK** means fake data.

## Feature summary

- Workspaces: list, select (`?ws=`)
- Top bar: Start / Stop / **Fork** / Checkpoint / Rollback
- Files: directory tree, file-name search, text saving, image preview
- Snapshots: `agentvfs workspace log`
- Branches: list / create / delete / merge
- Status: `stats.memory`, telemetry, GC dry-run

Not included: Firecracker / cross-host VM fork, Monaco, auth, policy editor.
