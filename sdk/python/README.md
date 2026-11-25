# agentvfs Python SDK

A **stdlib-only** Python client for the `agentvfs-repo` repository-authority
sidecar. No third-party dependencies, no LLM-framework binding: it speaks the
sidecar's Unix-socket line-JSON protocol and nothing else.

```
success  {"ok": true,  "result": ...}
failure  {"ok": false, "error": {"kind": ..., "message": ...}}
```

One connection per request; the authority answers one line and closes.

## Layout

- `agentvfs/client.py` — `RepoClient`, `Turn`, error types
- `agentvfs/coordinator.py` — resumable watch/fan-in/custom-resolution coordination
- `agentvfs/__init__.py` — public exports
- `dogfood.py` — three-agent, edit-operation, and two-authority network
  scenarios against real sidecars (see below)
- `tests/` — unit tests against a scripted fake authority

## Quickstart

```python
from agentvfs import RepoClient

client = RepoClient("/path/to/authority.sock", timeout=30.0)   # or $AGENTVFS_SOCKET
client.ping()                       # caches result["capabilities"]

client.workspace_create("ws", "topic", from_head=base_hex, root="/host/dir")
with client.turn("ws", agent="agent-a", task="demo", turn=1) as turn:
    with turn.tool_call("write-edit"):
        ...write plain files under the host directory...
print(turn.commit_id)               # committed automatically at turn exit
```

Start the sidecar the SDK talks to:

```
agentvfs-repo serve --store S --socket /path/to/authority.sock
```

## API and semantics

**Capabilities.** `ping()` caches the authority's advertised `capabilities`
(`fan-in`, `remote-lifecycle`, `watch-v1`, `commit-metadata-v2`,
`artifact-fetch-v1`, `remote-push-v1`, `merge-replan-v1`,
`merge-resolve-entry-v1`, `edit-ops-v1`, `resource-limits-v1`).
`require_capability(name)` raises `CapabilityMissing`; ops that would
silently degrade on an old authority gate on it (structured turn/tool
provenance → `commit-metadata-v2`, `fan_in`/`fan_in_status` → `fan-in`,
`remote_*` → `remote-lifecycle`, `watch` → `watch-v1`, `merge_replan` →
`merge-replan-v1`, `replace_bytes`/nonempty `edit_ops` → `edit-ops-v1`, workspace-backed custom
resolutions → `merge-resolve-entry-v1`).
Agent/task/label provenance remains available through the older AVC1 fields.

**Workspace lifecycle.** `workspace_create(workspace, branch, from_head,
root)` forks an unborn branch (CAS-published at `from_head`); `root` makes a
host-directory workspace whose plain files are the editing surface.
`workspace_attach` re-attaches a branch or a directory (`allow_stale` for a
directory behind its branch). `status` / `diff` inspect; `commit` harvests
(host) and publishes; `refresh` rebuilds from the branch head, discarding
the delta — host directories are never refreshed implicitly, so after
another slot advances the branch, refresh is the explicit "my edits may go"
step. `workspace_detach` drops the slot (`discard=True` for a dirty API
slot).

**Turn / tool-call provenance.** `client.turn(workspace, agent=, task=,
turn=)` auto-commits once on clean exit (nothing commits if the body
raises). Nested `turn.tool_call("name")` blocks record tool-call provenance;
the commit is labeled with the most recently entered tool call (derived
`turn=N tool_call=X` label unless `label=` overrides). Don't call `commit`
inside a turn. Commit DTOs expose matching optional `turn_id` and
`tool_call_id` fields; provenance-free commits retain their AVC1 encoding.

**Atomic edit operations.** `show(target)` exposes persisted operations as an
`edit_ops` list of `{path_hex, start, end, replacement_hex}` on the commit DTO;
commits without operations return an empty list. Inside a turn,
`turn.replace_bytes(root, path, start, end, replacement)` edits a host file
and records the operation for AVC3. `start`/`end` always address the file at
its first edit in that turn; multiple edits must use increasing,
non-overlapping original ranges, while the client adjusts current disk
offsets automatically. Nonempty operations require `edit-ops-v1`. During a
merge, Pando replays each side's operations against the direct parent and
checks the exact side bytes before using them, so non-overlapping edits can
merge without line diff, including binary files. Missing, stale, overlapping,
or mismatched logs fall back to chunk/text/snapshot conflict handling.
Ordinary snapshot commits and AVC1/AVC2 encoding are unchanged.

**Lazy workspaces and harvest.** API workspace create/attach/refresh loads only
the root page. Lookup and direct-children reads load uncached CAS tree pages on
demand; full iteration/restore/serialization materializes on demand. The first
lazy commit uses the full fallback, then complete reuse caches enable incremental
commits. Host harvest runs prepare/scan/apply: registry and repository control
are released during file reads, then base/delta, host stat, and staging objects
are revalidated before applying. Changed inputs or reclaimed staging return
`would_block` for an explicit retry. The accept loop uses `poll(2)` readiness
waiting rather than a fixed 20 ms sleep. Each lazy base's decoded-page cache
uses a bounded LRU: `AGENTVFS_LAZY_PAGE_CACHE_PAGES` defaults to 1024 pages per
tree and zero means unlimited. Evicted pages are reloaded from CAS and failed
loads are not cached. This does not bound eager materialized bases, large
individual pages, aggregate workspaces, or process RSS.

**Scale and control-plane quotas.** `scale_dogfood.py` measures cold
create/attach, concurrent watch, clean+conflicted fan-in, restart, GC, RSS/HWM,
and harvest-vs-ping latency at 10/32/100 workspaces. Set
`AGENTVFS_SCALE_ENFORCE_BUDGET=1` to enforce the P146 latency budgets; without
it, runs are measurements. `AGENTVFS_MAX_WORKSPACES` (default unlimited),
`AGENTVFS_MAX_WATCHERS` (default 256), `AGENTVFS_FAN_IN_MAX_SOURCES` (default
128), `AGENTVFS_MAX_DIRTY_ENTRIES`, and `AGENTVFS_MAX_DIRTY_BYTES` (both default
unlimited) bound accepted work. Zero means unlimited. Excess work returns
`would_block`; existing fan-in reports can always continue. `ping` reports
unlimited limits as JSON `null`. Dirty harvests are checked on a cloned overlay
before apply, so a rejected Status/Diff/Commit does not add its delta to the
live overlay. Dirty bytes are the actual blob/chunk content bytes, not
compressed record or manifest sizes. These are control-plane backpressure
limits, not hard RSS or tenant-security limits. The separate opt-in
`bash scripts/gate38-real-sandbox-scale.sh` KVM gate runs real 2/4/8 guests
with independent stores, conflict continue, guest/authority SIGKILL recovery,
fresh-guest verification, and sampled aggregate process RSS. It uses a
two-page lazy cache to exercise eviction; it is not a 100-sandbox or hard
memory-bound claim.

**Network distribution.** Start a remote authority with
`agentvfs-repo serve --store S --socket X --listen 127.0.0.1:9000` and a
nonempty `AGENTVFS_REMOTE_TOKEN` in its environment. Set the same token in
every authority that serves or calls these remote endpoints (the SDK process
itself does not need it). The current HTTP listener is a trusted-network
research surface, not TLS or multi-tenant authorization.
`clone(url, source_ref)` / `fetch_remote(...)` fetch an immutable, indexed AVC
artifact into a remote-tracking ref, downloading only missing objects through
direct HTTP or an optional dfdaemon `proxy`. `push(url, source_ref,
target_ref, operation_id, expected_old=...)` uploads an exact commit for remote
closure verification, fast-forward checking, and CAS publication. `pull(...)`
is fetch plus the existing merge lifecycle; conflicts return a durable plan
and `merged: false`. These are authority-side operations, so the Python client
continues to use only the local Unix socket. Network methods default to a
300-second request timeout.

**Fan-in.** `fan_in(workspace, operation_id, sources,
continue_on_conflict, ...)` integrates source branches in order and returns
the durable report (unwrapped from `result.report`; statuses include
`Complete`, `CompletedWithIssues`, `Conflicted`, `Blocked`; per-source steps
carry `Integrated`/`Conflicted`/`Failed`/`Pending`/`Planned`). The
`operation_id` is the
idempotency and restart key: re-sending the **identical request** replays
the stored report; a different request under the same id refuses with
`invalid_input`. Reports are durable objects — after an authority crash,
`fan_in_status(operation_id)` recovers the report on the restarted
authority. A conflicted step keeps an open plan in the store. Ordinary `fan_in` retries
replay terminal reports; after recording resolutions, `fan_in_continue(workspace,
operation_id)` explicitly adopts ready plans, replans stale resolutions, and
writes integrated steps back to the same report.

**Resumable coordination.** `IntegrationCoordinator` composes these operations
without a private database: `enroll` creates explicit members, `wait_heads`
resumes coalescing watches, `integrate` starts a pinned fan-in, and
`resolve_conflicts(report, resolver)` drives ready plans through continue. The
resolver receives a `ConflictTask`, prepares every unresolved path in a host
workspace, and returns its slot id. `resolution_workspace(task, workspace,
root)` creates or reattaches that workspace at the plan's exact `ours` commit;
use `client.turn(...)` there to retain resolver provenance. Recovery requires
an attached clean target workspace. A ready plan is continued without calling
the resolver again, so a new coordinator can take over after `kill -9`. A
changed conflict produces a new plan id: allocate a fresh resolution slot/root
(the default branch includes the plan id), rather than reusing the old plan's
resolution slot.

**Watch.** `watch(workspace, known_head=None, timeout_ms=None)` waits for
the workspace branch head to move past `known_head` (`None`/omitted =
expected unborn) and returns `{"workspace", "branch", "head", "changed"}`.
`timeout_ms` defaults to and is clamped at **30000**. The stream is a
**coalescing hint, not a reliable per-event queue**: multiple commits may
arrive as one `changed=true`, and there is no replay — to keep following,
**resync by reconnecting** with the returned `head` as the next
`known_head`. A parked watch does not block other clients (the authority
releases its registry while waiting).

**Merge plans.** `merge_plan(workspace, source)` builds a durable plan
against the workspace branch; the result is the PlanDto (`id` handle,
`status` `open` while conflicts are unresolved / `ready` once publishable,
`conflicts` with base/ours/theirs snapshots). `merge_resolve(plan, path,
resolution)` records `ours|theirs|base|delete` per path. With
`resolution="workspace", workspace="resolution-slot"`, the authority harvests
the same conflict path from that host workspace and stores its live
blob/symlink/tree as a custom resolution; trees are re-serialized instead of
trusting overlay hashes. This supports merged content different from every
input side. `merge_commit` publishes. Plans **fail closed**: if the target
branch advanced after the
plan was built, `merge_commit` returns `would_block`. `merge_replan(plan)`
pins the original source commit, reads the current target head, and carries
a resolution only when the conflict's path, kind, and all three input Entries
are unchanged. Changed conflicts must be resolved again; both the old and new
plans remain durable until explicitly committed or aborted, and publication
still uses expected-old CAS. Verified edit operations, disjoint v4 chunks,
and bounded non-overlapping UTF-8 text edits may produce a ready plan without
manual resolution; every other input keeps the explicit conflict lifecycle.
`merge_abort` deletes a plan.

**Remote lifecycle.** `remote_list(prefix)`, `remote_prune(remote_ref,
expected_old)` and `remote_forget(remote_ref, head)` are compare-and-swap
ops on remote refs: prune only while the ref still sits at `expected_old`;
forget only an already-pruned ref whose head is exactly `head` (repeating a
forget returns `forgotten: false`).

**Also:** `shutdown`, `checkpoint` (fsync pending objects), `gc` (refuses
dirty workspaces), `log(workspace, limit)` / `show(target)` (commit
metadata, entries, parent DAG), `workspace_list`, `fan_in_status`.
`call(op, **params)` is the escape hatch for protocol operations without a
named wrapper, such as `fan-in-abort` and `fan-in-forget`.

**Errors.** Every failure raises `AgentVfsError` with `.kind` / `.message`.
Authority failures use the wire kinds verbatim (`would_block`,
`not_found`, `invalid_input`, `conflict`, `permission_denied`, `io`);
client-side failures use `timeout` (request deadline), `protocol` (envelope
violation), `capability`, and `io` (transport). `CapabilityMissing` and
`ProtocolError` are subclasses.

## Tests

```sh
# unit tests (fake authority; no binary needed)
python3 -m unittest discover -s sdk/python/tests -v

# + the dogfood, against the real sidecar
AGENTVFS_REPO_BIN="$PWD/target/debug/agentvfs-repo" \
    python3 -m unittest discover -s sdk/python/tests -v
```

## Dogfood

`dogfood.py` spawns one real `agentvfs-repo serve` sidecar plus **three
independent Python agent processes** (plain `subprocess` children of the
unittest coordinator doing real SDK work — these are not LLM calls). The
agents fork at a base commit; A and C edit independent paths, B edits the
shared path; the coordinator parks `watch`es on the agent branches *before*
they commit, advances `main`, fan-ins with `continue_on_conflict` (A
integrates, B conflicts, C integrates), `kill -9`s and restarts the
authority, recovers the fan-in report via `fan_in_status`, replans B against
the current target and reuses its still-compatible `theirs` resolution (the
pre-crash plan fails closed), then refreshes the stale host directory and
verifies every file and the full two-parent DAG. `EditOperationDogfood`
uses two `replace_bytes` agents on a NUL-containing file, kills and restarts
the authority, publishes their durable merge plan, and verifies exact binary
content and GC. `NetworkDogfood` covers the two-authority remote lifecycle.
`coordinator_dogfood.py` adds P145: three agent processes produce a conflict,
the authority restarts, a separate resolver coordinator commits custom content
and is killed before continue, and a fresh coordinator closes the report. The
final checks cover exact custom content, DAG, resolver provenance, idempotent
replay, GC, and another restart.

```sh
AGENTVFS_REPO_BIN="$PWD/target/debug/agentvfs-repo" python3 sdk/python/dogfood.py -v
AGENTVFS_REPO_BIN="$PWD/target/debug/agentvfs-repo" \
  python3 -m unittest coordinator_dogfood.CoordinatorDogfood -v
```

`AGENTVFS_REPO_BIN` defaults to `target/debug/agentvfs-repo` relative to the
repository root; discovery skips the dogfood when no binary is present.
