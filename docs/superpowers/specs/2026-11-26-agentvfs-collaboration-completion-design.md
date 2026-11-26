# Pando collaboration completion: workspace, merge, and runtime semantics

Status: landed (p156), with Gate46 and applicable KVM validation. This design
is intentionally not ordered by workload measurements. Merge-commit rebase is
outside this milestone. RAM is never three-way merged.

## 1. Shared invariants

- Rust remains the only implementation target for repository and filesystem
  semantics. Python is allowed for SDK code and operator-installed merge
  plugins.
- Existing AVC1/AVC2/AVC3 objects keep their bytes and hashes. New commit
  fields require a new explicit format. Existing merge plans remain readable.
- Every automatic merge is deterministic, bounded, and falls back to the
  existing conflict lifecycle when its inputs or verification are inadequate.
- Plugin executables and merge policies are operator configuration, never
  executable instructions supplied by an agent-controlled workspace.
- Every store has one writer. Independent stores are joined by verified
  transfer and merge, not by shared pack writes.
- A ref CAS is the publication authority. Surface materialization and mounted
  view adoption are idempotent follow-up operations, not a fictitious
  distributed transaction.

## 2. Unified workspace control plane

A `WorkspaceSession` exposes common identity, deployment, capabilities,
status, diffs, and these publication operations:

```text
prepare(provenance) -> durable PublishIntent
publish(intent)     -> idempotent expected-old CAS result
adopt(result)       -> idempotent surface/view adoption
recover()           -> settle an interrupted publication/adoption
```

A `PublishIntent` names the session, branch, expected old head, serialized
tree, prepared commit, provenance, surface fingerprint, and whether CAS has
published. It is written and fsynced before publication, remains discoverable
after restart, and pins its commit/tree closure against GC.

Host, API, and sandbox adapters share this state machine while retaining
their different physical operations:

- Host prepares through the existing low-lock harvest/revalidation path and
  adopts by updating the working-tree view and workspace metadata. Directory
  materialization is convergent and recoverable, not falsely atomic.
- API workspaces serialize their existing `WorkingTree` overlay. If edits
  arrive after prepare and that session's prepared commit becomes the head,
  the next prepare atomically reattaches the complete delta to its own
  published base; unrelated stale heads still require explicit resolution.
- Sandbox preparation uses the mounted daemon's control lock and existing
  capture/land discipline. Its store remains its only writer. A clean fs-arm
  commit need not rebuild the view it just published; an interrupted mount is
  rebuilt or marked for recovery when its owner reattaches.

Capabilities distinguish directory harvest, mounted views, block capture,
runtime snapshots, and the scope of dirty status. A host directory's
unharvested edits are not claimed to be visible in an overlay-only status.

The same conformance cases run for API, host, sandbox-core, and mixed
fixtures: repeated prepare, repeated publish, CAS loss, crash before/after
CAS, crash before adopt, recovery, dirty/stale behavior, and GC. Transparent
host POSIX is a separate adapter and is not required by this milestone.

## 3. Rename-aware three-way merge

Rename detection compares the base independently with each side. A rename
edge requires its source to be absent from that side. Exact content and inode
identity are preferred; host workspaces persist `(dev,ino) -> inode_id`
origins during materialization and harvest so real renames, including
rename-plus-edit and restart, preserve identity. Similarity matching is
bounded and deterministic.
Copies, ambiguous candidates, tied scores, kind changes, occupied base paths,
and budget overflow do not produce guessed edges.

The merge operates on logical units containing base/ours/theirs paths rather
than assuming that one path names the same file on every side. Each unit has
a stable identity for durable conflicts, resolutions, and replanning.

The required matrix includes:

- rename versus unchanged: take the renamed entry;
- rename versus in-place edit: merge at the renamed destination;
- both rename to one destination: merge content at that destination;
- both rename to different destinations: conflicts at both destinations with
  shared-source rename metadata, allowing keep-one/keep-both/delete-both
  resolutions without silently duplicating the old path;
- rename versus delete: a rename-aware delete/edit conflict at the destination;
- rename versus an independent add at the destination: destination conflict;
- directory rename: remap descendants and apply the same rules per child;
- swaps: independent exact edges remain deterministic;
- copy versus edit: the copy stays independent while the source follows the
  ordinary edit merge.

Resolutions remove obsolete member paths so old names cannot reappear as
ghost files. A replan carries a resolution only when the logical unit and all
three input entries remain compatible.

## 4. Verified semantic and binary plugins

The merge pipeline retains verified operations, chunks, structured JSON, and
bounded text merging. Operator-registered semantic plugins run before a
conflict is emitted. Binary handlers apply only to recognized binary formats.
No plugin is selected from agent-controlled content.

A plugin request contains the path, language/format, three input hashes and
contents, and hard resource limits. A result contains output, output hash,
plugin identity/version, and an attestation. Plugin identity hashes cover the
canonical registration, executable, absolute script inputs, and fixed
arguments, so replacing a script at the same path changes the identity. Semantic source results also
contain base-to-side edits. The core accepts a result only after checking:

- base plus ours edits reproduces ours, and likewise for theirs;
- returned input/output/plugin identities match the request and registration;
- output size and execution time are within bounds;
- the reference implementation reparses the output successfully.

External plugins use a versioned one-process/one-request protocol with an
empty environment, bounded input/output, and a wall-clock timeout that kills
the process. Invalid output is rejected and falls back to the ordinary
conflict path.

The reference source plugin uses Python's standard-library `ast` to merge
independent top-level definitions or non-overlapping statements while
preserving original source slices. Changes to the same node conflict. The
reference binary plugin merges disjoint ZIP entries using `zipfile`; core
format validation and attestation checks run before acceptance. These are
format-specific implementations, not a claim of generic source or binary
semantic merging.

A deterministic decision report records each attempted stage, fallback
reason, policy/plugin identity, and resulting content identity.

## 5. Versioned JSON policies

Without an explicit policy, strict JSON behavior is unchanged: recursive
objects may merge, while arrays and differently changed scalars conflict.
Delete/edit, malformed JSON, duplicate keys, and unknown policies fail closed.

A versioned policy uses RFC 6901 pointers with longest-prefix rule selection.
It supports:

- keyed arrays of objects with one unique scalar key per element, recursive
  per-key merging, and deterministic output ordering;
- explicitly declared sets with three-way add/remove semantics;
- explicitly declared counters using checked base plus both deltas and
  optional bounds;
- bounded ordered-array merging with unambiguous anchors; same-anchor or
  delete/edit ambiguity remains a conflict;
- an explicit `conflict` rule for paths that must never auto-merge.

Counter overflow, duplicate keys, missing identities, unsupported values,
unknown policy versions, and limit overflow disable the affected automatic
merge. Conflicts retain their file path and add bounded JSON Pointer details
so an agent can resolve a precise field without misidentifying the file.

## 6. Binary handling

Binary detection uses bounded magic/format checks and never by itself implies
mergeability. The conflict metadata distinguishes selection, workspace
regeneration, a registered format-specific plugin, and report-only handling.
Compiled artifacts should normally be regenerated from source. Unsupported
binary content remains an explicit conflict. There is no generic binary
semantic merge mode.

## 7. Faithful runtime transfer

`runtime_snapshot_ref` remains an optional commit field. New commits may
carry a bounded canonical VMM compatibility descriptor in a new AVC format;
older commit encodings are unchanged when it is absent.

Capture/land publishes the commit backpointer as part of the checkpoint
protocol:

```text
serialize/fsync filesystem tree at expected head
capture and land manifest M naming that exact tree
write commit { tree, parents, runtime_snapshot_ref: M, compatibility }
publish the commit with expected-old CAS
```

The existing tree-root memory anchor remains crash-window protection. Commit
runtime refs are direct GC roots. Retention pruning continues to use actual
commit reachability: a runtime-linked ancestor may be pruned only when that
same commit remains reachable from live history, never merely because its
tree matches another commit.

A faithful bundle contains both the ordinary filesystem closure and every
linked memory closure. Memory export preserves manifest identity: sparse v4
manifests are not densified during transfer. It includes parent manifests,
device tails, and all referenced page chunks with bounded depth/cycle/missing
checks. A nearest-first layered memory reader resolves records across child
and parent stores. Export streams through temporary files rather than
buffering the snapshot in memory. The bundle is deterministic,
range-readable, resumable, and skips records already present at the
destination. Every accepted range is durable before the next one is read.

Import verifies each record and the complete filesystem and memory closures,
fsyncs the memory store, and only then publishes the destination ref. A
failure publishes nothing. Existing filesystem-only fetch continues to reject
runtime-linked commits rather than stripping the field. A tree-only checkout
is a separate explicit operation.

The repository HTTP surface exposes the bundle independently of the existing
AVPA artifact and advertises a new capability. Clients must select faithful
bundle transfer when runtime-linked history is present.

## 8. Runtime selection, restore, and recapture

A new two-parent merge commit has no runtime ref unless a compatible snapshot
whose manifest filesystem root exactly equals the final merge tree already
exists. Parent commits retain their original runtime refs.

Runtime reuse requires all of:

- the final commit tree exactly equals the snapshot's `fs_root`;
- VMM kind/version and required machine configuration match;
- the complete memory closure is resident and verified.

Otherwise the merge commit carries no runtime ref. A running guest may adopt
the filesystem commit only through the existing clean merge-back boundary;
a later quiescent checkpoint recaptures a new paired snapshot. Cold restore
uses the linked snapshot when compatible, or requires an explicit
filesystem-only boot followed by recapture. No path combines memory pages
from two sides.

## 9. Acceptance

The implementation is complete only when:

- old commit and merge-plan fixtures remain readable;
- API/host/sandbox/mixed workspace conformance passes crash and GC cases;
- the full rename matrix passes without copy or ghost-path regressions;
- AST and ZIP reference plugins merge valid disjoint inputs and reject
  tampered attestations, timeouts, malformed output, and overlapping edits;
- every JSON policy and its failure modes pass, with strict behavior unchanged
  when no policy is configured;
- dense and sparse runtime bundles round-trip through restart and GC, thin
  transfer and corruption cases fail correctly, and filesystem-only transfer
  still refuses runtime-linked commits;
- runtime reuse/recapture decisions pass exact-tree and compatibility tests;
- authority and Python SDK expose the new capabilities without removing any
  existing operation;
- the complete agentvfs test suite, clippy, and the applicable process and
  sandbox gates pass on the final integrated tree.

## 10. Recorded validation

- `scripts/gate46-collaboration-completion.sh` passes all workspace, merge,
  runtime, authority/SDK, full Rust, and clippy checks.
- `gate35-live-merge-back` passes 27/27 real KVM checks and
  `gate31-mixed-sandbox` passes 28/28 checks.
- `gate9d` D2 eager-restore fails in a guest kernel panic, matching the
  already-recorded pre-P131 D2 failure class; it is not claimed as a new
  runtime regression or a passing gate.
