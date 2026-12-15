//! Pando M1 repository authority: one resident single-writer sidecar per
//! integration pack store, plus the wire protocol and JSON DTOs its clients
//! speak. RAFS-free: no image, no VMM, no mounted inode table — everything
//! rides the Rust [`Repository`]/[`Workspace`]/[`HostWorkspace`] surface.
//!
//! # Single-writer authority
//!
//! [`Authority::open`] opens the pack store for writing
//! ([`ObjectStore::new_pack`] + `init_layout`), which takes and holds the
//! store's `writer.lock` flock for the authority's whole lifetime. Clients
//! never touch the store directly; every mutation is a request through the
//! socket and the authority's local request mutex serializes them. Network
//! I/O runs outside that registry lock; local CAS and follower refresh keep
//! the same serialization (fine-grained concurrency remains future work).
//!
//! # Wire protocol
//!
//! Local clients use a Unix socket, one line-JSON request per connection and
//! one line-JSON response. Remote clone/fetch/push/pull leaves this local API
//! unchanged: mutable refs and uploads use authenticated direct HTTP, while
//! immutable AVPA artifacts support Range GET through direct HTTP or dfdaemon.
//! Success `{"ok":true,"result":...}`, failure
//! `{"ok":false,"error":{"kind":...,"message":...}}`. Request bodies are
//! bounded by [`MAX_REQUEST_BYTES`]. Error kinds are stable strings mapped
//! from `io::ErrorKind` (`would_block`, `not_found`, `invalid_input`,
//! `conflict`, `permission_denied`, `io`).
//!
//! Paths and provenance cross the wire as UTF-8 JSON. Raw-byte capability is
//! NOT weakened: the library layer below still carries `Vec<u8>` vpaths, and
//! every DTO that can face a non-UTF-8 path reports it losslessly as
//! `path_hex` alongside a `String::from_utf8_lossy` `path` rendering. Merge
//! resolutions exposed over the wire are the named policies
//! (`ours|theirs|base|delete`) plus `workspace`: with `workspace` naming an
//! attached host directory, the authority harvests that slot and
//! materializes a custom `MergeResolution::Entry` from the conflict path's
//! live state (capability `merge-resolve-entry-v1`; directories are
//! re-serialized because the overlay's tree hash may be stale or ZERO).
//! Other raw `MergeResolution::Entry` closures stay a library-level
//! capability.
//!
//! # Watch
//!
//! `watch` is a long-poll against a workspace branch and a caller-supplied
//! head. It waits with the registry lock released, wakes on ref-mutating
//! requests or shutdown, and returns the current head. Intermediate changes
//! may coalesce; clients resynchronize after reconnect rather than relying on
//! an in-memory event queue.
//!
//! # Workspace lifecycle
//!
//! The registry maps client-chosen workspace ids to attached
//! [`Workspace`]s (API-only) or [`HostWorkspace`]s (explicit host
//! directory). Operations that move a branch ref refresh clean API-only
//! followers. Host directories always require an explicit refresh before
//! their unharvested edits may be discarded; they become stale after another
//! slot advances the same branch and their next commit fails loudly.

use std::collections::BTreeMap;
use std::io::{self, Read, Seek, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::hash::{hash_to_hex, hex_to_hash_strict, Hash};
use crate::host_workspace::{DirScan, HostWorkspace};
use crate::inspection::{CommitDetails, CommitSummary};
use crate::merge_state::{MergePlan, MergePlanStatus, MergeResolution};
use crate::object_store::ObjectStore;
use crate::repository::{map_cas, CommitProvenance, CommitPublication, Repository};
use crate::resource::{dirty_usage, ResourceLimits, WatchQuota};
use crate::tree_delta::DeltaOp;
use crate::working_tree::{Entry, EntryKind, WorkingTree};
use crate::workspace::{Deployment, Workspace, WorkspaceStatus};

/// Wire protocol version (bumped on incompatible request/result changes).
pub const PROTOCOL_VERSION: u32 = 1;
/// A request line longer than this fails with `invalid_input` before parsing.
pub const MAX_REQUEST_BYTES: usize = 1 << 20;
/// `log` limit when the request omits one.
const DEFAULT_LOG_LIMIT: usize = 100;
/// Default idle connection lifetime and HTTP socket I/O safety net.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(600);
/// Maximum number of accepted Unix-socket connections; excess waits in backlog.
const DEFAULT_MAX_CONNECTIONS: usize = 1024;
const DEFAULT_WATCH_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_WATCH_TIMEOUT: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------
// wire DTOs
// ---------------------------------------------------------------------------

fn hex(h: &Hash) -> String {
    hash_to_hex(h)
}

fn hex_opt(h: Option<&Hash>) -> Option<String> {
    h.map(hash_to_hex)
}

fn unlimited_limit(limit: usize) -> Option<usize> {
    (limit != usize::MAX).then_some(limit)
}

fn path_hex(path: &[u8]) -> String {
    let mut out = String::with_capacity(path.len() * 2);
    for byte in path {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn kind_str(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::Blob => "blob",
        EntryKind::Tree => "tree",
        EntryKind::Symlink => "symlink",
        EntryKind::Deleted => "deleted",
        EntryKind::Device => "device",
        EntryKind::Fifo => "fifo",
        EntryKind::Socket => "socket",
    }
}

/// One tree entry. `path` is lossy UTF-8; `path_hex` is the lossless raw
/// vpath so a client can round-trip non-UTF-8 names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct EntryDto {
    pub path: String,
    pub path_hex: String,
    pub kind: &'static str,
    pub hash: String,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub attrs: Option<String>,
}

fn entry_dto(path: &[u8], entry: &Entry) -> EntryDto {
    EntryDto {
        path: String::from_utf8_lossy(path).into_owned(),
        path_hex: path_hex(path),
        kind: kind_str(entry.kind),
        hash: hex(&entry.hash),
        mode: entry.mode,
        uid: entry.uid,
        gid: entry.gid,
        attrs: entry.attrs.as_ref().map(hex),
    }
}

/// One conflicted merge path. Side snapshots are `None` where a side has the
/// path absent or deleted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ConflictDto {
    pub path: String,
    pub path_hex: String,
    pub kind: &'static str,
    pub file_kind: &'static str,
    pub resolution_hints: Vec<&'static str>,
    pub base: Option<EntryDto>,
    pub ours: Option<EntryDto>,
    pub theirs: Option<EntryDto>,
    pub resolution: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rename: Option<crate::merge::PathRename>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub json_details: Vec<crate::structured_merge::JsonConflictDetail>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decision_stages: Vec<crate::merge::StageTrace>,
}

fn side_entry(path: &[u8], side: &Option<Entry>) -> Option<EntryDto> {
    side.as_ref().map(|entry| entry_dto(path, entry))
}

fn resolution_str(resolution: &MergeResolution) -> &'static str {
    match resolution {
        MergeResolution::Ours => "ours",
        MergeResolution::Theirs => "theirs",
        MergeResolution::Base => "base",
        MergeResolution::Delete => "delete",
        MergeResolution::Entry(_) => "custom",
    }
}

fn conflict_file_kind(store: &ObjectStore, conflict: &crate::merge::MergeConflict) -> &'static str {
    let entries = [&conflict.base, &conflict.ours, &conflict.theirs]
        .into_iter()
        .filter_map(|entry| entry.as_ref())
        .collect::<Vec<_>>();
    let Some(first) = entries.first() else {
        return "structural";
    };
    if entries.iter().any(|entry| entry.kind != first.kind) {
        return "structural";
    }
    match first.kind {
        EntryKind::Tree => return "tree",
        EntryKind::Symlink => return "symlink",
        EntryKind::Device | EntryKind::Fifo | EntryKind::Socket | EntryKind::Deleted => {
            return "special";
        }
        EntryKind::Blob => {}
    }
    let mut json = conflict.path.ends_with(b".json");
    for entry in entries {
        let Ok(view) = store.open_blob(&entry.hash) else {
            return "unknown";
        };
        if view.payload_size > 4 * 1024 * 1024 {
            return "binary";
        }
        let Ok(bytes) = store.read_blob(&entry.hash) else {
            return "unknown";
        };
        if bytes.contains(&0) || std::str::from_utf8(&bytes).is_err() {
            return "binary";
        }
        json &= crate::structured_merge::parse_json(&bytes)
            .is_some_and(|value| value.is_object());
    }
    if json { "json" } else { "text" }
}

fn resolution_hints(file_kind: &'static str) -> Vec<&'static str> {
    match file_kind {
        "text" | "json" | "tree" => vec!["ours", "theirs", "base", "delete", "workspace"],
        "binary" => vec!["ours", "theirs", "regenerate", "report"],
        _ => vec!["ours", "theirs", "report"],
    }
}

fn conflict_dto(
    store: &ObjectStore,
    conflict: &crate::merge::MergeConflict,
    extras: &Option<crate::merge_state::MergePlanExtras>,
) -> ConflictDto {
    let file_kind = conflict_file_kind(store, conflict);
    let trace = extras.as_ref().and_then(|extras| {
        extras
            .report
            .paths
            .iter()
            .find(|trace| trace.path == conflict.path)
    });
    ConflictDto {
        path: String::from_utf8_lossy(&conflict.path).into_owned(),
        path_hex: path_hex(&conflict.path),
        kind: match conflict.kind {
            crate::merge::MergeConflictKind::BothModified => "both_modified",
            crate::merge::MergeConflictKind::DeleteEdit => "delete_edit",
            crate::merge::MergeConflictKind::AddAdd => "add_add",
            crate::merge::MergeConflictKind::Structural => "structural",
        },
        file_kind,
        resolution_hints: resolution_hints(file_kind),
        base: side_entry(&conflict.path, &conflict.base),
        ours: side_entry(&conflict.path, &conflict.ours),
        theirs: side_entry(&conflict.path, &conflict.theirs),
        resolution: conflict.resolution.as_ref().map(resolution_str),
        rename: trace.and_then(|trace| trace.rename.clone()),
        json_details: trace
            .map(|trace| {
                trace
                    .stages
                    .iter()
                    .flat_map(|stage| stage.json_conflicts.clone())
                    .collect()
            })
            .unwrap_or_default(),
        decision_stages: trace.map(|trace| trace.stages.clone()).unwrap_or_default(),
    }
}

/// A durable merge plan, as stored in the `mplan` object.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PlanDto {
    pub id: String,
    pub target_branch: String,
    pub base: String,
    pub ours: String,
    pub theirs: String,
    pub kind: &'static str,
    pub tree: Option<String>,
    pub prepared_commit: Option<String>,
    pub status: &'static str,
    pub conflicts: Vec<ConflictDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options_digest: Option<String>,
}

pub fn plan_dto(store: &ObjectStore, plan: &MergePlan) -> io::Result<PlanDto> {
    let extras = store.read_merge_plan_extras(&plan.id).map_err(map_cas)?;
    Ok(PlanDto {
        id: hex(&plan.id),
        target_branch: plan.target_branch.clone(),
        base: hex(&plan.base),
        ours: hex(&plan.ours),
        theirs: hex(&plan.theirs),
        kind: match plan.kind {
            crate::merge::MergeKind::UpToDate => "up_to_date",
            crate::merge::MergeKind::FastForward => "fast_forward",
            crate::merge::MergeKind::Merge => "merge",
        },
        tree: hex_opt(plan.tree.as_ref()),
        prepared_commit: hex_opt(plan.prepared_commit.as_ref()),
        status: match plan.status {
            MergePlanStatus::Open => "open",
            MergePlanStatus::Ready => "ready",
        },
        conflicts: plan
            .conflicts
            .iter()
            .map(|conflict| conflict_dto(store, conflict, &extras))
            .collect(),
        options_digest: extras
            .as_ref()
            .map(|extras| hex(&extras.report.options_digest)),
    })
}

#[derive(Clone, Debug, Serialize)]
pub struct RebasePlanDto {
    pub id: String,
    pub branch: String,
    pub original_head: String,
    pub onto: String,
    pub remaining: Vec<String>,
    pub replayed: usize,
    pub total: usize,
    pub prepared_commit: Option<String>,
    pub plan: PlanDto,
}

pub fn rebase_plan_dto(
    store: &ObjectStore,
    plan: &crate::rebase_state::RebasePlan,
) -> io::Result<RebasePlanDto> {
    Ok(RebasePlanDto {
        id: hex(&plan.id),
        branch: plan.branch.clone(),
        original_head: hex(&plan.original_head),
        onto: hex(&plan.onto),
        remaining: plan.remaining.iter().map(hex).collect(),
        replayed: plan.replayed,
        total: plan.total,
        prepared_commit: hex_opt(plan.prepared_commit.as_ref()),
        plan: plan_dto(store, &plan.merge)?,
    })
}

pub fn rebase_outcome_dto(
    store: &ObjectStore,
    outcome: &crate::rebase::RebaseOutcome,
) -> io::Result<Value> {
    Ok(match outcome {
        crate::rebase::RebaseOutcome::Completed(completion) => json!({
            "status": "completed",
            "root": hex(&completion.root),
            "head": hex(&completion.head),
            "original_head": hex(&completion.original_head),
            "replayed": completion.replayed,
        }),
        crate::rebase::RebaseOutcome::Planned(plan) => {
            let status = match plan.merge.status {
                MergePlanStatus::Open => "open",
                MergePlanStatus::Ready => "ready",
            };
            json!({"status": status, "rebase": rebase_plan_dto(store, plan)?})
        }
    })
}

/// Commit metadata for the wire. `session_id`/`label` keep the original AVC1
/// provenance encoding; `turn_id`/`tool_call_id` carry the structured AVC2
/// fields when present, and the p135-derived values (or null) for old AVC1
/// commits. `edit_ops` exposes the verified AVC3 operations for read-only
/// inspection; absent operations serialize as an empty list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RuntimeCompatDto {
    pub vmm: String,
    pub vmm_version: String,
    pub mem_bytes: u64,
    pub vcpus: u32,
    pub machine: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CommitDto {
    pub tree: String,
    pub parents: Vec<String>,
    pub session_id: u64,
    pub timestamp_ns: u64,
    pub label: String,
    pub policy_version: u32,
    pub agent_id: String,
    pub task_id: String,
    pub agent_state_ref: Option<String>,
    pub runtime_snapshot_ref: Option<String>,
    pub turn_id: Option<u64>,
    pub tool_call_id: Option<String>,
    pub edit_ops: Vec<EditOpDto>,
    pub runtime_compat: Option<RuntimeCompatDto>,
}

fn commit_dto(commit: &crate::commit::Commit) -> CommitDto {
    CommitDto {
        tree: hex(&commit.tree),
        parents: commit.parents.iter().map(hex).collect(),
        session_id: commit.session_id,
        timestamp_ns: commit.timestamp_ns,
        label: commit.label.clone(),
        policy_version: commit.policy_version,
        agent_id: commit.agent_id.clone(),
        task_id: commit.task_id.clone(),
        agent_state_ref: hex_opt(commit.agent_state_ref.as_ref()),
        runtime_snapshot_ref: hex_opt(commit.runtime_snapshot_ref.as_ref()),
        turn_id: commit.turn_id,
        tool_call_id: commit.tool_call_id.clone(),
        edit_ops: commit
            .edit_ops
            .iter()
            .map(|op| EditOpDto {
                path_hex: path_hex(&op.path),
                start: op.start,
                end: op.end,
                replacement_hex: path_hex(&op.replacement),
            })
            .collect(),
        runtime_compat: commit.runtime_compat.as_ref().map(|compat| RuntimeCompatDto {
            vmm: compat.vmm.clone(),
            vmm_version: compat.vmm_version.clone(),
            mem_bytes: compat.mem_bytes,
            vcpus: compat.vcpus,
            machine: compat.machine.clone(),
        }),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CommitSummaryDto {
    pub id: String,
    pub commit: CommitDto,
}

fn summary_dto(summary: &CommitSummary) -> CommitSummaryDto {
    CommitSummaryDto {
        id: hex(&summary.id),
        commit: commit_dto(&summary.commit),
    }
}

/// Dirty ops (the live diff vocabulary: mkdir/file/symlink/delete with UTF-8
/// paths — `live_diff` fails loudly on non-UTF-8 dirty paths, so the JSON
/// array is always round-trippable).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DirtyOps(pub Vec<DeltaOp>);

/// One registered workspace. `deployment` is always `"host"` on the wire
/// (API-only workspaces have no sandbox runtime either); `root` distinguishes
/// a directory-backed workspace from an API-only one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WorkspaceInfoDto {
    pub id: String,
    pub branch: String,
    pub deployment: &'static str,
    pub root: Option<String>,
    pub head: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FetchDto {
    pub commit: String,
    pub remote_ref: String,
    pub objects: u64,
    pub bytes: u64,
    pub objects_present: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_refs: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ArtifactFetchDto {
    pub commit: String,
    pub remote_ref: String,
    pub objects: u64,
    pub bytes: u64,
    pub objects_present: u64,
    pub bytes_fetched: u64,
    pub ranges_fetched: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotent: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_refs: Option<Vec<String>>,
}

impl ArtifactFetchDto {
    fn new(outcome: crate::transfer::ArtifactFetchOutcome) -> Self {
        Self {
            commit: hex(&outcome.transfer.commit),
            remote_ref: outcome.transfer.remote_ref,
            objects: outcome.transfer.stats.objects,
            bytes: outcome.transfer.stats.bytes,
            objects_present: outcome.transfer.stats.objects_present,
            bytes_fetched: outcome.bytes_fetched,
            ranges_fetched: outcome.ranges_fetched,
            idempotent: None,
            runtime_refs: None,
        }
    }
}

/// Response envelope. `result` rides only on success, `error` only on failure.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Response {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ProtocolError>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProtocolError {
    pub kind: String,
    pub message: String,
}

impl Response {
    pub fn ok(result: Value) -> Self {
        Self {
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(kind: &str, message: &str) -> Self {
        Self {
            ok: false,
            result: None,
            error: Some(ProtocolError {
                kind: kind.to_string(),
                message: message.to_string(),
            }),
        }
    }
}

/// Stable failure kinds for the wire. `AlreadyExists` (duplicate workspace /
/// live authority) maps to `conflict`; `WouldBlock` (lost CAS race, stale
/// view, unresolved merge) stays `would_block`.
pub fn error_kind(err: &io::Error) -> &'static str {
    match err.kind() {
        io::ErrorKind::WouldBlock => "would_block",
        io::ErrorKind::NotFound => "not_found",
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => "invalid_input",
        io::ErrorKind::AlreadyExists => "conflict",
        io::ErrorKind::PermissionDenied => "permission_denied",
        _ => "io",
    }
}

// ---------------------------------------------------------------------------
// requests
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditOpDto {
    pub path_hex: String,
    pub start: u64,
    pub end: u64,
    pub replacement_hex: String,
}

/// One authority request, tagged by `"op"`. Optional fields follow the CLI
/// flag surface; all strings are UTF-8 JSON.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum Request {
    Ping,
    Shutdown,
    WorkspaceCreate {
        workspace: String,
        branch: String,
        from: Option<String>,
        root: Option<String>,
    },
    WorkspaceAttach {
        workspace: String,
        root: Option<String>,
        branch: Option<String>,
        #[serde(default)]
        allow_stale: bool,
    },
    WorkspaceList,
    WorkspaceDetach {
        workspace: String,
        #[serde(default)]
        discard: bool,
    },
    Refresh {
        workspace: String,
    },
    Status {
        workspace: String,
        #[serde(default)]
        harvest: bool,
    },
    Watch {
        workspace: String,
        known_head: Option<String>,
        timeout_ms: Option<u64>,
    },
    Commit {
        workspace: String,
        agent: Option<String>,
        task: Option<String>,
        turn: Option<u64>,
        tool_call: Option<String>,
        label: Option<String>,
        #[serde(default)]
        edit_ops: Vec<EditOpDto>,
    },
    WorkspacePrepare {
        workspace: String,
        agent: Option<String>,
        task: Option<String>,
        turn: Option<u64>,
        tool_call: Option<String>,
        label: Option<String>,
        #[serde(default)]
        edit_ops: Vec<EditOpDto>,
    },
    WorkspacePublish {
        workspace: String,
        intent: Option<String>,
    },
    WorkspaceAdopt {
        workspace: String,
        intent: Option<String>,
    },
    WorkspaceRecover {
        workspace: String,
    },
    WorkspaceAbort {
        workspace: String,
        intent: String,
    },
    Diff {
        workspace: String,
        #[serde(default)]
        harvest: bool,
    },
    Log {
        workspace: String,
        limit: Option<u64>,
    },
    Show {
        target: String,
    },
    Restore {
        workspace: String,
        source: String,
        /// UTF-8 paths to restore.
        #[serde(default)]
        paths: Vec<String>,
        /// Raw-byte paths to restore (lowercase hex), for names the UTF-8
        /// JSON surface cannot spell.
        #[serde(default)]
        paths_hex: Vec<String>,
    },
    Fetch {
        source_store: String,
        source_ref: String,
        remote_ref: String,
        #[serde(default)]
        source_parents: Vec<String>,
        expected_old: Option<String>,
        #[serde(default)]
        bundle: bool,
    },
    FetchRemote {
        url: String,
        source_ref: String,
        remote_ref: String,
        proxy: Option<String>,
        expected_old: Option<String>,
        min_run_bytes: Option<u64>,
        scheduling_policy: Option<String>,
        #[serde(default)]
        bundle: bool,
    },
    Push {
        url: String,
        source_ref: String,
        target_ref: String,
        expected_old: Option<String>,
        operation_id: String,
        #[serde(default)]
        bundle: bool,
    },
    Pull {
        workspace: String,
        url: String,
        source_ref: String,
        remote_ref: String,
        proxy: Option<String>,
        expected_old: Option<String>,
        min_run_bytes: Option<u64>,
        scheduling_policy: Option<String>,
        #[serde(default)]
        bundle: bool,
        agent: Option<String>,
        task: Option<String>,
        turn: Option<u64>,
        tool_call: Option<String>,
        label: Option<String>,
    },
    FanIn {
        workspace: String,
        operation_id: String,
        sources: Vec<String>,
        #[serde(default)]
        continue_on_conflict: bool,
        agent: Option<String>,
        task: Option<String>,
        turn: Option<u64>,
        tool_call: Option<String>,
        label: Option<String>,
    },
    FanInStatus {
        operation_id: String,
    },
    FanInContinue {
        workspace: String,
        operation_id: String,
    },
    FanInList,
    FanInAbort {
        operation_id: String,
    },
    FanInForget {
        operation_id: String,
    },
    RemoteList {
        prefix: Option<String>,
    },
    RemotePrune {
        remote_ref: String,
        expected_old: String,
    },
    RemoteForget {
        remote_ref: String,
        head: String,
    },
    MergePlan {
        workspace: String,
        source: String,
    },
    MergeStatus {
        plan: String,
    },
    MergeReplan {
        plan: String,
    },
    MergeReport {
        plan: String,
    },
    MergeResolve {
        plan: String,
        /// UTF-8 conflict path — exactly one of `path` / `path_hex`.
        path: Option<String>,
        /// Lossless raw-byte conflict path (lowercase hex), for conflicts the
        /// UTF-8 JSON surface cannot spell. Exactly one of `path` / `path_hex`.
        path_hex: Option<String>,
        resolution: String,
        /// Host workspace slot for `resolution: "workspace"`: the slot is
        /// harvested and the conflict path's live entry becomes a custom
        /// `MergeResolution::Entry`. Required by — and only valid with — the
        /// `workspace` resolution.
        workspace: Option<String>,
    },
    MergeAbort {
        plan: String,
    },
    MergeCommit {
        plan: String,
        agent: Option<String>,
        task: Option<String>,
        turn: Option<u64>,
        tool_call: Option<String>,
        label: Option<String>,
    },
    RebaseStart {
        workspace: String,
        onto: String,
        expected_head: String,
        #[serde(default)]
        allow_rewrite: bool,
    },
    RebaseStatus {
        plan: String,
    },
    RebaseContinue {
        plan: String,
    },
    RebaseAbort {
        plan: String,
    },
    Reset {
        workspace: String,
        target: String,
    },
    Revert {
        workspace: String,
        target: String,
        agent: Option<String>,
        task: Option<String>,
        turn: Option<u64>,
        tool_call: Option<String>,
        label: Option<String>,
    },
    Prune {
        branch: String,
    },
    Checkpoint,
    Gc,
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, format!("agentvfs: {msg}"))
}

fn conflict_err(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::AlreadyExists, format!("agentvfs: {msg}"))
}

fn parse_hash_field(field: &str, value: &str) -> io::Result<Hash> {
    hex_to_hash_strict(value)
        .ok_or_else(|| invalid(format!("{field} '{value}' is not a 64-hex-digit hash")))
}

/// The wire form of a merge resolution: the four named policies, or the
/// workspace-backed custom entry (`"workspace"` + a `workspace` slot).
enum WireResolution {
    Named(MergeResolution),
    Workspace,
}

fn parse_resolution(value: &str) -> io::Result<WireResolution> {
    match value {
        "ours" => Ok(WireResolution::Named(MergeResolution::Ours)),
        "theirs" => Ok(WireResolution::Named(MergeResolution::Theirs)),
        "base" => Ok(WireResolution::Named(MergeResolution::Base)),
        "delete" => Ok(WireResolution::Named(MergeResolution::Delete)),
        "workspace" => Ok(WireResolution::Workspace),
        other => Err(invalid(format!(
            "resolution '{other}' must be one of ours|theirs|base|delete|workspace"
        ))),
    }
}

/// Decode a lowercase-hex byte-pair string into raw bytes — the lossless
/// input form for raw vpaths the UTF-8 JSON surface cannot spell.
fn decode_hex_bytes(field: &str, value: &str) -> io::Result<Vec<u8>> {
    let hex = value.as_bytes();
    if !hex.len().is_multiple_of(2)
        || !hex
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
    {
        return Err(invalid(format!(
            "{field} '{value}' must be lowercase hex byte pairs"
        )));
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    for pair in hex.chunks(2) {
        let parsed = std::str::from_utf8(pair)
            .ok()
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        out.push(parsed.ok_or_else(|| invalid(format!("{field} '{value}' is not valid hex")))?);
    }
    Ok(out)
}

/// Turn/tool-call provenance: `turn` rides the AVC1 `session_id` field;
/// `--label` overrides the derived `turn=N tool_call=X` label (p135 format).
fn provenance_from(
    agent: Option<String>,
    task: Option<String>,
    turn: Option<u64>,
    tool_call: Option<String>,
    label: Option<String>,
) -> io::Result<CommitProvenance> {
    if label.is_some() && tool_call.is_some() {
        return Err(invalid(
            "tool_call cannot be combined with a custom label; omit one of them".to_string(),
        ));
    }
    let turn = turn.unwrap_or(0);
    Ok(CommitProvenance {
        agent_id: agent.unwrap_or_default(),
        task_id: task.unwrap_or_default(),
        session_id: turn,
        policy_version: 0,
        label: match (label, tool_call) {
            (Some(label), _) => label,
            (None, Some(tool_call)) => format!("turn={turn} tool_call={tool_call}"),
            (None, None) => String::new(),
        },
    })
}

fn edit_ops_from_dto(ops: &[EditOpDto]) -> io::Result<Vec<crate::commit::EditOp>> {
    ops.iter()
        .map(|op| {
            Ok(crate::commit::EditOp {
                path: decode_hex_bytes("edit_ops.path_hex", &op.path_hex)?,
                start: op.start,
                end: op.end,
                replacement: decode_hex_bytes("edit_ops.replacement_hex", &op.replacement_hex)?,
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// authority state
// ---------------------------------------------------------------------------

/// One attached workspace session. API-only slots carry an overlay session;
/// directory-backed slots own the host session and its mutex.
enum Attached {
    Api(crate::workspace_session::ApiSession),
    Host(crate::host_workspace::HostSession),
}

impl Attached {
    fn with_ws<T>(&self, f: impl FnOnce(&Workspace) -> T) -> T {
        match self {
            Attached::Api(session) => f(session.workspace()),
            Attached::Host(session) => f(session.lock().workspace()),
        }
    }

    fn session(&self) -> &dyn crate::workspace_session::WorkspaceSession {
        match self {
            Attached::Api(session) => session,
            Attached::Host(session) => session,
        }
    }

    fn branch(&self) -> String {
        self.with_ws(|ws| ws.branch().to_string())
    }

    /// Branch comparison without the allocation `branch()` pays, for the
    /// per-slot scan `refresh_branch_slots` runs on every commit.
    fn branch_eq(&self, other: &str) -> bool {
        self.with_ws(|ws| ws.branch() == other)
    }

    fn root(&self) -> Option<PathBuf> {
        match self {
            Attached::Api(_) => None,
            Attached::Host(session) => Some(session.lock().root().to_path_buf()),
        }
    }

    fn needs_host_dir(op: &str) -> io::Error {
        invalid(format!(
            "{op} requires a host directory workspace (created with a root)"
        ))
    }

    fn harvest(&self, op: &str) -> io::Result<()> {
        match self {
            Attached::Api(_) => Err(Self::needs_host_dir(op)),
            Attached::Host(session) => session.lock().harvest().map(|_| ()),
        }
    }

    fn check_dirty_limits(&self, limits: &ResourceLimits) -> io::Result<()> {
        self.with_ws(|ws| {
            let (entries, bytes) = dirty_usage(ws.store(), ws.tree())?;
            limits.check_dirty(entries, bytes)
        })
    }

    fn commit(
        &self,
        provenance: &CommitProvenance,
        edit_ops: &[crate::commit::EditOp],
        limits: &ResourceLimits,
        scan: Option<DirScan>,
    ) -> io::Result<CommitPublication> {
        match self {
            Attached::Api(session) => {
                let ws = session.workspace();
                let (entries, bytes) = dirty_usage(ws.store(), ws.tree())?;
                limits.check_dirty(entries, bytes)?;
                ws.commit_with_edit_ops(provenance, edit_ops)
            }
            Attached::Host(session) => {
                let mut host = session.lock();
                match scan {
                    Some(scan) => {
                        host.harvest_apply_and_commit(scan, Some(limits), provenance, edit_ops)
                    }
                    None => {
                        host.harvest()?;
                        let (entries, bytes) =
                            dirty_usage(host.workspace().store(), host.workspace().tree())?;
                        limits.check_dirty(entries, bytes)?;
                        host.commit_with_edit_ops(provenance, edit_ops)
                    }
                }
            }
        }
    }

    fn refresh(&self, repo: &Repository) -> io::Result<Option<Hash>> {
        match self {
            Attached::Api(session) => repo.workspace_refresh(session.workspace()),
            Attached::Host(session) => session.lock().refresh(),
        }
    }

    fn prepare(
        &self,
        provenance: &CommitProvenance,
        edit_ops: &[crate::commit::EditOp],
    ) -> io::Result<crate::session_state::PublishIntent> {
        self.session().prepare_with_edit_ops(provenance, edit_ops)
    }

    fn publish(
        &self,
        intent: &crate::session_state::PublishIntent,
    ) -> io::Result<crate::workspace_session::PublishOutcome> {
        self.session().publish(intent)
    }

    fn adopt(
        &self,
        outcome: &crate::workspace_session::PublishOutcome,
    ) -> io::Result<crate::workspace_session::AdoptOutcome> {
        self.session().adopt(outcome)
    }

    fn recover(&self) -> io::Result<crate::workspace_session::RecoveryReport> {
        self.session().recover()
    }

    fn abort(&self, intent: &Hash) -> io::Result<bool> {
        self.session().abort(intent)
    }

    fn intent_for_publication(
        &self,
        intent: Option<Hash>,
    ) -> io::Result<crate::session_state::PublishIntent> {
        let identity = self.session().identity();
        let store = self.with_ws(|ws| ws.repository().store_arc());
        if let Some(id) = intent {
            let intent = store.read_publish_intent(&id).map_err(map_cas)?;
            if intent.session_id != identity.session_id || intent.branch != identity.branch {
                return Err(invalid(format!(
                    "intent {id} does not belong to workspace session '{}'",
                    identity.session_id
                )));
            }
            return Ok(intent);
        }
        let intents = crate::workspace_session::session_intents(
            &store,
            &identity.session_id,
            &identity.branch,
        )?;
        match intents.as_slice() {
            [intent] => Ok(intent.clone()),
            [] => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "agentvfs: workspace has no durable publication intent",
            )),
            _ => {
                let mut unpublished = intents.iter().filter(|intent| !intent.published);
                match (unpublished.next(), unpublished.next()) {
                    (Some(intent), None) => Ok(intent.clone()),
                    _ => Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "agentvfs: multiple publication intents exist; specify an intent id",
                    )),
                }
            }
        }
    }
}

fn intent_value(intent: &crate::session_state::PublishIntent) -> Value {
    json!({
        "id": hex(&intent.id),
        "operation_id": intent.operation_id,
        "session_id": intent.session_id,
        "branch": intent.branch,
        "base": hex_opt(intent.base.as_ref()),
        "tree": hex(&intent.tree),
        "prepared_commit": hex_opt(intent.prepared_commit.as_ref()),
        "provenance": intent.provenance,
        "surface_fingerprint": hex(&intent.surface_fingerprint),
        "published": intent.published,
        "created_at_ns": intent.created_at_ns,
        "edit_ops": intent.edit_ops.iter().map(|op| EditOpDto {
            path_hex: path_hex(&op.path),
            start: op.start,
            end: op.end,
            replacement_hex: path_hex(&op.replacement),
        }).collect::<Vec<_>>(),
    })
}

fn publish_value(outcome: &crate::workspace_session::PublishOutcome) -> Value {
    use crate::workspace_session::PublishState;
    let (status, root, commit, current) = match &outcome.state {
        PublishState::Published { root, commit } => {
            ("published", Some(hex(root)), Some(hex(commit)), None)
        }
        PublishState::AlreadyPublished { root, commit } => {
            ("already_published", Some(hex(root)), Some(hex(commit)), None)
        }
        PublishState::Conflicted { current } => {
            ("conflicted", None, None, hex_opt(current.as_ref()))
        }
    };
    json!({
        "status": status,
        "root": root,
        "commit": commit,
        "current": current,
        "intent": intent_value(&outcome.intent),
    })
}

fn adopt_value(outcome: &crate::workspace_session::AdoptOutcome) -> Value {
    use crate::workspace_session::AdoptOutcome;
    match outcome {
        AdoptOutcome::Adopted { head } => json!({"status": "adopted", "head": hex(head)}),
        AdoptOutcome::AlreadyAdopted { head } => {
            json!({"status": "already_adopted", "head": hex(head)})
        }
        AdoptOutcome::NeedsRecovery { reason } => {
            json!({"status": "needs_recovery", "reason": reason})
        }
    }
}

fn recovery_value(report: &crate::workspace_session::RecoveryReport) -> Value {
    use crate::workspace_session::RecoveryAction;
    let settled = report
        .settled
        .iter()
        .map(|settled| {
            let (status, head, current, reason) = match &settled.action {
                RecoveryAction::Completed { head } => {
                    ("completed", Some(hex(head)), None, None)
                }
                RecoveryAction::SurfaceDrifted { reason } => {
                    ("surface_drifted", None, None, Some(reason.clone()))
                }
                RecoveryAction::NeedsRecovery { head, reason } => {
                    ("needs_recovery", Some(hex(head)), None, Some(reason.clone()))
                }
                RecoveryAction::Conflicted { current } => {
                    ("conflicted", None, hex_opt(current.as_ref()), None)
                }
            };
            json!({
                "intent_id": hex(&settled.intent_id),
                "status": status,
                "head": head,
                "current": current,
                "reason": reason,
                "adopt": settled.adopt.as_ref().map(adopt_value),
            })
        })
        .collect::<Vec<_>>();
    json!({"settled": settled})
}

struct Slot {
    id: String,
    /// Shared so a long operation can hold the handle while the registry
    /// guard is released.
    attached: std::sync::Arc<Attached>,
}

#[derive(Default)]
struct Registry {
    slots: Vec<Slot>,
}

impl Registry {
    fn slot_index(&self, id: &str) -> Option<usize> {
        self.slots.iter().position(|slot| slot.id == id)
    }

    fn slot(&self, id: &str) -> io::Result<&Slot> {
        self.slot_index(id)
            .map(|index| &self.slots[index])
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("agentvfs: workspace '{id}' is not attached to this authority"),
                )
            })
    }

    fn slot_mut(&mut self, id: &str) -> io::Result<&mut Slot> {
        match self.slot_index(id) {
            Some(index) => Ok(&mut self.slots[index]),
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("agentvfs: workspace '{id}' is not attached to this authority"),
            )),
        }
    }

    fn info_dto(&self, slot: &Slot) -> io::Result<WorkspaceInfoDto> {
        let head = slot.attached.with_ws(|ws| ws.head())?;
        Ok(WorkspaceInfoDto {
            id: slot.id.clone(),
            branch: slot.attached.branch().to_string(),
            deployment: "host",
            root: slot
                .attached
                .root()
                .map(|root| root.to_string_lossy().into_owned()),
            head: hex_opt(head.as_ref()),
        })
    }

    /// Refresh clean API-only followers on `branch`. Host directories are
    /// never refreshed implicitly: their unharvested edits are invisible to
    /// the overlay, so only an explicit refresh request may discard them.
    fn refresh_branch_slots(
        &mut self,
        repo: &Repository,
        branch: &str,
        except: Option<&str>,
    ) -> io::Result<Vec<String>> {
        let mut refreshed = Vec::new();
        for slot in &mut self.slots {
            if Some(slot.id.as_str()) == except || !slot.attached.branch_eq(branch) {
                continue;
            }
            if matches!(slot.attached.as_ref(), Attached::Host(_))
                || slot.attached.with_ws(|ws| ws.tree().has_pending_delta())
            {
                continue;
            }
            slot.attached.refresh(repo)?;
            refreshed.push(slot.id.clone());
        }
        Ok(refreshed)
    }
}

#[derive(Clone, Debug)]
struct RemoteFetch {
    url: String,
    source_ref: String,
    remote_ref: String,
    proxy: Option<String>,
    expected_old: Option<String>,
    min_run_bytes: Option<u64>,
    scheduling_policy: Option<String>,
    bundle: bool,
}

/// The resident authority for one integration pack store.
pub struct Authority {
    repo: Arc<Repository>,
    registry: Mutex<Registry>,
    watchers: Condvar,
    watch_quota: WatchQuota,
    limits: ResourceLimits,
    shutdown: AtomicBool,
}

fn load_merge_configuration(
    store_root: &Path,
) -> io::Result<(
    crate::merge::MergeOptions,
    Option<crate::merge_plugins::PluginRegistry>,
)> {
    fn read_bounded(path: &Path) -> io::Result<Option<Vec<u8>>> {
        const MAX_OPERATOR_CONFIG_BYTES: u64 = 1024 * 1024;
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if bytes.len() as u64 > MAX_OPERATOR_CONFIG_BYTES {
            return Err(invalid(format!(
                "operator merge config '{}' exceeds {MAX_OPERATOR_CONFIG_BYTES} bytes",
                path.display()
            )));
        }
        Ok(Some(bytes))
    }

    let options_path = store_root.join("merge-options.json");
    let options = match read_bounded(&options_path)? {
        Some(bytes) => serde_json::from_slice::<crate::merge::MergeOptions>(&bytes)
            .map_err(|error| invalid(format!("invalid {}: {error}", options_path.display())))?,
        None => crate::merge::MergeOptions {
            rename: crate::rename_detect::RenameOptions {
                enabled: true,
                ..crate::rename_detect::RenameOptions::default()
            },
            ..crate::merge::MergeOptions::default()
        },
    };
    let registry_path = store_root.join("merge-plugins.json");
    let registry = match read_bounded(&registry_path)? {
        Some(bytes) => {
            let registry: crate::merge_plugins::PluginRegistry =
                serde_json::from_slice(&bytes).map_err(|error| {
                    invalid(format!("invalid {}: {error}", registry_path.display()))
                })?;
            registry.validate().map_err(map_cas)?;
            Some(registry)
        }
        None => None,
    };
    options.validate(registry.as_ref()).map_err(map_cas)?;
    Ok((options, registry))
}

impl Authority {
    /// Open `store_root` as the authority's single writer. The pack store's
    /// `writer.lock` is taken here and held for the authority's lifetime; a
    /// second live writer on the same root fails immediately.
    pub fn open(store_root: &Path) -> io::Result<Self> {
        Self::open_with_limits(store_root, ResourceLimits::from_env()?)
    }

    pub fn open_with_limits(store_root: &Path, limits: ResourceLimits) -> io::Result<Self> {
        let store = ObjectStore::new_pack(store_root);
        store.init_layout().map_err(map_cas)?;
        let (merge_options, merge_registry) = load_merge_configuration(store_root)?;
        let mut repository = Repository::from_arc(Arc::new(store));
        repository
            .configure_merge(merge_options.clone(), merge_registry.clone())
            .map_err(map_cas)?;
        Ok(Self {
            repo: Arc::new(repository),
            registry: Mutex::new(Registry::default()),
            watchers: Condvar::new(),
            watch_quota: WatchQuota::new(limits.max_watchers),
            limits,
            shutdown: AtomicBool::new(false),
        })
    }

    pub fn repository(&self) -> &Repository {
        &self.repo
    }

    fn merge_context(&self) -> crate::merge::MergeContext<'_> {
        self.repo.merge_context()
    }

    pub fn should_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    /// Handle one request line and render the response line. Protocol
    /// failures (bad JSON, unknown op, missing fields) are `invalid_input`
    /// responses, never panics.
    pub fn handle_line(&self, line: &str) -> String {
        let line = line.trim();
        let response = match serde_json::from_str::<Request>(line) {
            Ok(request) => match self.handle(&request) {
                Ok(result) => Response::ok(result),
                Err(e) => Response::err(error_kind(&e), &e.to_string()),
            },
            Err(e) => Response::err("invalid_input", &format!("agentvfs: bad request: {e}")),
        };
        serde_json::to_string(&response).unwrap_or_else(|e| {
            serde_json::to_string(&Response::err(
                "io",
                &format!("agentvfs: failed to render response: {e}"),
            ))
            .expect("static error response serializes")
        })
    }

    /// Dispatch one parsed request. The registry mutex serializes ordinary
    /// workspace operations; network I/O, host directory scans, and watch
    /// waits run outside it so other clients can make progress.
    pub fn handle(&self, request: &Request) -> io::Result<Value> {
        let remote = match request {
            Request::FetchRemote {
                url,
                source_ref,
                remote_ref,
                proxy,
                expected_old,
                min_run_bytes,
                scheduling_policy,
                bundle,
            } => Some(self.fetch_remote(RemoteFetch {
                url: url.clone(),
                source_ref: source_ref.clone(),
                remote_ref: remote_ref.clone(),
                proxy: proxy.clone(),
                expected_old: expected_old.clone(),
                min_run_bytes: *min_run_bytes,
                scheduling_policy: scheduling_policy.clone(),
                bundle: *bundle,
            })),
            Request::Push {
                url,
                source_ref,
                target_ref,
                expected_old,
                operation_id,
                bundle,
            } => Some(self.push_remote(
                url,
                source_ref,
                target_ref,
                expected_old.as_deref(),
                operation_id,
                *bundle,
            )),
            Request::Pull {
                workspace,
                url,
                source_ref,
                remote_ref,
                proxy,
                expected_old,
                min_run_bytes,
                scheduling_policy,
                bundle,
                agent,
                task,
                turn,
                tool_call,
                label,
            } => Some(self.pull_remote(
                workspace,
                RemoteFetch {
                    url: url.clone(),
                    source_ref: source_ref.clone(),
                    remote_ref: remote_ref.clone(),
                    proxy: proxy.clone(),
                    expected_old: expected_old.clone(),
                    min_run_bytes: *min_run_bytes,
                    scheduling_policy: scheduling_policy.clone(),
                    bundle: *bundle,
                },
                provenance_from(
                    agent.clone(),
                    task.clone(),
                    *turn,
                    tool_call.clone(),
                    label.clone(),
                )?,
            )),
            _ => None,
        };
        if let Some(result) = remote {
            self.watchers.notify_all();
            return result;
        }
        let registry = self
            .registry
            .lock()
            .expect("agentvfs: authority registry poisoned");
        let notify_watchers = matches!(
            request,
            Request::Shutdown
                | Request::WorkspaceCreate { .. }
                | Request::Commit { .. }
                | Request::WorkspacePublish { .. }
                | Request::WorkspaceRecover { .. }
                | Request::Fetch { .. }
                | Request::FanIn { .. }
                | Request::FanInContinue { .. }
                | Request::RemotePrune { .. }
                | Request::MergeCommit { .. }
                | Request::Reset { .. }
                | Request::Revert { .. }
        );
        let result = self.handle_inner(request, registry);
        if notify_watchers {
            self.watchers.notify_all();
        }
        result
    }

    fn handle_inner(
        &self,
        request: &Request,
        mut registry: std::sync::MutexGuard<'_, Registry>,
    ) -> io::Result<Value> {
        match request {
            Request::Ping => Ok(json!({
                "pong": true,
                "service": "agentvfs-repo",
                "protocol": PROTOCOL_VERSION,
                "capabilities": [
                    "fan-in",
                    "remote-lifecycle",
                    "watch-v1",
                    "commit-metadata-v2",
                    "artifact-fetch-v1",
                    "remote-push-v1",
                    "runtime-bundle-v1",
                    "workspace-session-v1",
                    "merge-replan-v1",
                    "merge-report-v1",
                    "edit-ops-v1",
                    "merge-resolve-entry-v1",
                    "merge-file-kind-v1",
                    "rebase-linear-v1",
                    "resource-limits-v1",
                ],
                "resource_limits": {
                    "max_workspaces": self.limits.max_workspaces,
                    "max_watchers": unlimited_limit(self.limits.max_watchers),
                    "fan_in_max_sources": unlimited_limit(self.limits.fan_in_max_sources),
                    "max_dirty_entries": self.limits.max_dirty_entries,
                    "max_dirty_bytes": self.limits.max_dirty_bytes,
                },
            })),
            Request::Shutdown => {
                self.shutdown.store(true, Ordering::SeqCst);
                Ok(json!({"shutdown": true}))
            }
            Request::WorkspaceCreate {
                workspace,
                branch,
                from,
                root,
            } => self.workspace_create(
                &mut registry,
                workspace,
                branch,
                from.as_deref(),
                root.as_deref(),
            ),
            Request::WorkspaceAttach {
                workspace,
                root,
                branch,
                allow_stale,
            } => self.workspace_attach(
                &mut registry,
                workspace,
                root.as_deref(),
                branch.as_deref(),
                *allow_stale,
            ),
            Request::WorkspaceList => {
                let mut workspaces = Vec::new();
                for slot in &registry.slots {
                    workspaces.push(serde_json::to_value(registry.info_dto(slot)?)?);
                }
                Ok(json!({"workspaces": workspaces}))
            }
            Request::WorkspaceDetach { workspace, discard } => {
                let index = registry.slot_index(workspace).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("agentvfs: workspace '{workspace}' is not attached"),
                    )
                })?;
                let slot = &registry.slots[index];
                let branch = slot.attached.branch().to_string();
                let dirty = slot.attached.with_ws(|ws| ws.tree().has_pending_delta());
                if dirty && !discard && matches!(slot.attached.as_ref(), Attached::Api(_)) {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "agentvfs: detaching a dirty API workspace requires --discard",
                    ));
                }
                let slot = registry.slots.remove(index);
                drop(slot);
                Ok(json!({
                    "workspace": workspace,
                    "branch": branch,
                    "detached": true,
                    "had_delta": dirty,
                }))
            }
            Request::Refresh { workspace } => {
                let slot = registry.slot_mut(workspace)?;
                let branch = slot.attached.branch().to_string();
                let head = slot.attached.refresh(&self.repo)?;
                Ok(json!({
                    "workspace": workspace,
                    "branch": branch,
                    "head": hex_opt(head.as_ref()),
                }))
            }
            Request::Status { workspace, harvest } => {
                if *harvest {
                    let (mut registry, scan) = self.scan_workspace(registry, workspace)?;
                    let had_scan = scan.is_some();
                    self.apply_harvest(&mut registry, workspace, scan)?;
                    let slot = registry.slot_mut(workspace)?;
                    let value = status_value(&slot.attached, !had_scan)?;
                    slot.attached.check_dirty_limits(&self.limits)?;
                    return Ok(value);
                }
                let slot = registry.slot_mut(workspace)?;
                status_value(&slot.attached, false)
            }
            Request::Watch {
                workspace,
                known_head,
                timeout_ms,
            } => {
                let known_head = match known_head {
                    Some(head) => Some(parse_hash_field("known_head", head)?),
                    None => None,
                };
                let timeout = match timeout_ms {
                    Some(ms) if *ms <= MAX_WATCH_TIMEOUT.as_millis() as u64 => {
                        Duration::from_millis(*ms)
                    }
                    Some(_) => {
                        return Err(invalid(format!(
                            "watch timeout_ms must be <= {}",
                            MAX_WATCH_TIMEOUT.as_millis()
                        )));
                    }
                    None => DEFAULT_WATCH_TIMEOUT,
                };
                let _permit = self.watch_quota.try_acquire()?;
                self.watch(registry, workspace, known_head, timeout)
            }
            Request::Commit {
                workspace,
                agent,
                task,
                turn,
                tool_call,
                label,
                edit_ops,
            } => {
                let provenance = provenance_from(
                    agent.clone(),
                    task.clone(),
                    *turn,
                    tool_call.clone(),
                    label.clone(),
                )?;
                let edit_ops = edit_ops_from_dto(edit_ops)?;
                let (registry, scan) = self.scan_workspace(registry, workspace)?;
                let attached = std::sync::Arc::clone(&registry.slot(workspace)?.attached);
                let branch = attached.branch();
                // The commit needs no registry state: the handle carries its
                // own session lock and the repository control lock, so the
                // guard is released for the apply + publish (as the host scan
                // already does) and retaken only for the slot refresh.
                drop(registry);
                let published = attached.commit(&provenance, &edit_ops, &self.limits, scan)?;
                let mut registry = self
                    .registry
                    .lock()
                    .expect("agentvfs: authority registry poisoned");
                let (refreshed, refresh_error) =
                    match registry.refresh_branch_slots(&self.repo, &branch, Some(workspace)) {
                        Ok(refreshed) => (refreshed, Value::Null),
                        Err(error) => (Vec::new(), json!(error.to_string())),
                    };
                Ok(json!({
                    "workspace": workspace,
                    "branch": branch,
                    "root": hex(&published.root),
                    "commit": hex(&published.commit),
                    "refreshed": refreshed,
                    "refresh_error": refresh_error,
                }))
            }
            Request::WorkspacePrepare {
                workspace,
                agent,
                task,
                turn,
                tool_call,
                label,
                edit_ops,
            } => {
                let provenance = provenance_from(
                    agent.clone(),
                    task.clone(),
                    *turn,
                    tool_call.clone(),
                    label.clone(),
                )?;
                let edit_ops = edit_ops_from_dto(edit_ops)?;
                let attached = std::sync::Arc::clone(&registry.slot(workspace)?.attached);
                drop(registry);
                let intent = attached.prepare(&provenance, &edit_ops)?;
                Ok(intent_value(&intent))
            }
            Request::WorkspacePublish { workspace, intent } => {
                let intent = intent
                    .as_deref()
                    .map(|value| parse_hash_field("intent", value))
                    .transpose()?;
                let attached = std::sync::Arc::clone(&registry.slot(workspace)?.attached);
                drop(registry);
                let intent = attached.intent_for_publication(intent)?;
                let outcome = attached.publish(&intent)?;
                Ok(publish_value(&outcome))
            }
            Request::WorkspaceAdopt { workspace, intent } => {
                let intent = intent
                    .as_deref()
                    .map(|value| parse_hash_field("intent", value))
                    .transpose()?;
                let attached = std::sync::Arc::clone(&registry.slot(workspace)?.attached);
                drop(registry);
                let intent = attached.intent_for_publication(intent)?;
                let outcome = attached.publish(&intent)?;
                let adopted = attached.adopt(&outcome)?;
                Ok(json!({
                    "publication": publish_value(&outcome),
                    "adopt": adopt_value(&adopted),
                }))
            }
            Request::WorkspaceRecover { workspace } => {
                let attached = std::sync::Arc::clone(&registry.slot(workspace)?.attached);
                drop(registry);
                let report = attached.recover()?;
                Ok(recovery_value(&report))
            }
            Request::WorkspaceAbort { workspace, intent } => {
                let id = parse_hash_field("intent", intent)?;
                let attached = std::sync::Arc::clone(&registry.slot(workspace)?.attached);
                drop(registry);
                Ok(json!({"aborted": attached.abort(&id)?}))
            }
            Request::Diff { workspace, harvest } => {
                if *harvest {
                    let (mut registry, scan) = self.scan_workspace(registry, workspace)?;
                    let had_scan = scan.is_some();
                    self.apply_harvest(&mut registry, workspace, scan)?;
                    let slot = registry.slot_mut(workspace)?;
                    if !had_scan {
                        slot.attached.harvest("diff --harvest")?;
                    }
                    slot.attached.check_dirty_limits(&self.limits)?;
                    let branch = slot.attached.branch().to_string();
                    let dirty = slot.attached.with_ws(|ws| ws.live_diff())?;
                    return Ok(json!({
                        "workspace": workspace,
                        "branch": branch,
                        "dirty": DirtyOps(dirty),
                    }));
                }
                let slot = registry.slot_mut(workspace)?;
                let branch = slot.attached.branch().to_string();
                let dirty = slot.attached.with_ws(|ws| ws.live_diff())?;
                Ok(json!({
                    "workspace": workspace,
                    "branch": branch,
                    "dirty": DirtyOps(dirty),
                }))
            }
            Request::Log { workspace, limit } => {
                let slot = registry.slot(workspace)?;
                let branch = slot.attached.branch().to_string();
                let limit = match limit {
                    Some(limit) => usize::try_from(*limit)
                        .map_err(|_| invalid(format!("limit {limit} exceeds usize")))?,
                    None => DEFAULT_LOG_LIMIT,
                };
                let log = self.repo.log(&branch, limit)?;
                let commits: Vec<CommitSummaryDto> = log.iter().map(summary_dto).collect();
                Ok(json!({
                    "workspace": workspace,
                    "branch": branch,
                    "commits": commits,
                }))
            }
            Request::Show { target } => {
                let target = parse_hash_field("target", target)?;
                Ok(show_value(&self.repo.show(&target)?)?)
            }
            Request::Restore {
                workspace,
                source,
                paths,
                paths_hex,
            } => {
                let source = parse_hash_field("source", source)?;
                let slot = registry.slot_mut(workspace)?;
                let branch = slot.attached.branch().to_string();
                let mut raw_paths: Vec<Vec<u8>> =
                    paths.iter().map(|path| path.as_bytes().to_vec()).collect();
                for hex in paths_hex {
                    raw_paths.push(decode_hex_bytes("paths_hex entry", hex)?);
                }
                if raw_paths.is_empty() {
                    return Err(invalid("restore requires at least one path".into()));
                }
                let path_slices: Vec<&[u8]> = raw_paths.iter().map(Vec::as_slice).collect();
                let dirty = match slot.attached.as_ref() {
                    Attached::Api(session) => session.workspace().restore_paths(&source, &path_slices)?,
                    Attached::Host(session) => session.lock().restore_paths(&source, &path_slices)?,
                };
                Ok(json!({
                    "workspace": workspace,
                    "branch": branch,
                    "dirty": DirtyOps(dirty),
                }))
            }
            Request::Fetch {
                source_store,
                source_ref,
                remote_ref,
                source_parents,
                expected_old,
                bundle,
            } => self.fetch(
                source_store,
                source_ref,
                remote_ref,
                source_parents,
                expected_old.as_deref(),
                *bundle,
            ),
            Request::FetchRemote { .. } | Request::Push { .. } | Request::Pull { .. } => {
                unreachable!("remote operations are handled before taking the registry lock")
            }
            Request::FanIn {
                workspace,
                operation_id,
                sources,
                continue_on_conflict,
                agent,
                task,
                turn,
                tool_call,
                label,
            } => {
                let existing = match self.repo.fan_in_status(operation_id) {
                    Ok(_) => true,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                    Err(error) => return Err(error),
                };
                if !existing {
                    self.limits.check_fan_in_sources(sources.len())?;
                }
                let (branch, registry) = if !existing {
                    let (mut registry, scan) = self.scan_workspace(registry, workspace)?;
                    self.apply_harvest(&mut registry, workspace, scan)?;
                    if registry
                        .slot(workspace)?
                        .attached
                        .with_ws(|ws| ws.tree().has_pending_delta())
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "agentvfs: fan-in requires a clean target workspace; commit first",
                        ));
                    }
                    let branch = registry.slot(workspace)?.attached.branch().to_string();
                    (branch, registry)
                } else {
                    let branch = registry.slot(workspace)?.attached.branch().to_string();
                    (branch, registry)
                };
                let request = crate::repository::FanInRequest {
                    operation_id: operation_id.clone(),
                    target_branch: branch,
                    sources: sources.clone(),
                    conflict_policy: if *continue_on_conflict {
                        crate::fan_in::FanInConflictPolicy::Continue
                    } else {
                        crate::fan_in::FanInConflictPolicy::Stop
                    },
                    provenance: provenance_from(
                        agent.clone(),
                        task.clone(),
                        *turn,
                        tool_call.clone(),
                        label.clone(),
                    )?,
                };
                // The run needs no registry state: its serialization is the
                // repository's own fan-in operation lock plus the per-ref CAS,
                // so the guard is released for the whole run (as the host scan
                // already does) and retaken only for the slot refresh.
                drop(registry);
                let report = self.repo.fan_in(&request)?;
                let mut registry = self
                    .registry
                    .lock()
                    .expect("agentvfs: authority registry poisoned");
                let (refreshed, refresh_error) =
                    match registry.refresh_branch_slots(&self.repo, &report.target_branch, None) {
                        Ok(refreshed) => (refreshed, Value::Null),
                        Err(error) => (Vec::new(), json!(error.to_string())),
                    };
                Ok(json!({
                    "report": report,
                    "refreshed": refreshed,
                    "refresh_error": refresh_error,
                }))
            }
            Request::FanInContinue {
                workspace,
                operation_id,
            } => {
                let existing = self.repo.fan_in_status(operation_id)?;
                if matches!(
                    existing.status,
                    crate::fan_in::FanInReportStatus::Complete
                        | crate::fan_in::FanInReportStatus::Aborted
                ) {
                    return Ok(json!({
                        "report": existing,
                        "refreshed": [],
                        "refresh_error": Value::Null,
                    }));
                }
                let (mut registry, scan) = self.scan_workspace(registry, workspace)?;
                self.apply_harvest(&mut registry, workspace, scan)?;
                let slot = registry.slot_mut(workspace)?;
                if slot.attached.branch() != existing.target_branch {
                    return Err(invalid(format!(
                        "fan-in continue workspace '{}' is on branch '{}', but operation '{}' targets '{}'",
                        workspace,
                        slot.attached.branch(),
                        operation_id,
                        existing.target_branch
                    )));
                }
                if slot.attached.with_ws(|ws| ws.tree().has_pending_delta()) {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "agentvfs: fan-in continue requires a clean target workspace; commit first",
                    ));
                }
                drop(registry);
                let report = self.repo.fan_in_continue(operation_id)?;
                let mut registry = self
                    .registry
                    .lock()
                    .expect("agentvfs: authority registry poisoned");
                let (refreshed, refresh_error) =
                    match registry.refresh_branch_slots(&self.repo, &report.target_branch, None) {
                        Ok(refreshed) => (refreshed, Value::Null),
                        Err(error) => (Vec::new(), json!(error.to_string())),
                    };
                Ok(json!({
                    "report": report,
                    "refreshed": refreshed,
                    "refresh_error": refresh_error,
                }))
            }
            Request::FanInStatus { operation_id } => {
                drop(registry);
                Ok(json!({
                    "report": self.repo.fan_in_status(operation_id)?,
                }))
            }
            Request::FanInList => {
                drop(registry);
                Ok(json!({
                    "reports": self.repo.fan_in_reports()?,
                }))
            }
            Request::FanInAbort { operation_id } => {
                drop(registry);
                Ok(json!({
                    "report": self.repo.fan_in_abort(operation_id)?,
                }))
            }
            Request::FanInForget { operation_id } => {
                drop(registry);
                Ok(json!({
                    "operation_id": operation_id,
                    "forgotten": self.repo.fan_in_forget(operation_id)?,
                }))
            }
            Request::RemoteList { prefix } => Ok(json!({
                "refs": self.repo.remote_refs(prefix.as_deref())?,
            })),
            Request::RemotePrune {
                remote_ref,
                expected_old,
            } => {
                let expected = parse_hash_field("expected_old", expected_old)?;
                Ok(json!({
                    "remote_ref": remote_ref,
                    "pruned": self.repo.remote_prune(remote_ref, expected)?,
                }))
            }
            Request::RemoteForget { remote_ref, head } => {
                let head = parse_hash_field("head", head)?;
                Ok(json!({
                    "remote_ref": remote_ref,
                    "forgotten": self.repo.remote_forget(remote_ref, &head)?,
                }))
            }
            Request::MergePlan { workspace, source } => {
                let slot = registry.slot(workspace)?;
                let branch = slot.attached.branch();
                let plan = self.repo.merge_plan_with_context(
                    source,
                    &branch,
                    &self.merge_context(),
                )?;
                Ok(serde_json::to_value(plan_dto(self.repo.store(), &plan)?)?)
            }
            Request::MergeStatus { plan } => {
                let id = parse_hash_field("plan", plan)?;
                let plan = self.repo.merge_status(&id)?;
                Ok(serde_json::to_value(plan_dto(self.repo.store(), &plan)?)?)
            }
            Request::MergeReplan { plan } => {
                let id = parse_hash_field("plan", plan)?;
                let plan = self.repo.merge_replan(&id)?;
                Ok(serde_json::to_value(plan_dto(self.repo.store(), &plan)?)?)
            }
            Request::MergeReport { plan } => {
                let id = parse_hash_field("plan", plan)?;
                let report = self.repo.merge_report(&id)?.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("merge plan {id} has no decision report"),
                    )
                })?;
                Ok(serde_json::to_value(report)?)
            }
            Request::MergeResolve {
                plan,
                path,
                path_hex,
                resolution,
                workspace,
            } => {
                let id = parse_hash_field("plan", plan)?;
                let raw_path = match (path, path_hex) {
                    (Some(path), None) => path.as_bytes().to_vec(),
                    (None, Some(hex)) => decode_hex_bytes("path_hex", hex)?,
                    (Some(_), Some(_)) => {
                        return Err(invalid(
                            "merge-resolve takes exactly one of path or path_hex".into(),
                        ))
                    }
                    (None, None) => {
                        return Err(invalid("merge-resolve requires path or path_hex".into()))
                    }
                };
                let resolution = match parse_resolution(resolution)? {
                    WireResolution::Named(named) => {
                        if workspace.is_some() {
                            return Err(invalid(format!(
                                "resolution '{resolution}' cannot be combined with --workspace; \
                                 only resolution 'workspace' takes a workspace"
                            )));
                        }
                        named
                    }
                    WireResolution::Workspace => {
                        let Some(workspace) = workspace.as_deref() else {
                            return Err(invalid(
                                "resolution 'workspace' requires --workspace naming an \
                                 attached host workspace"
                                    .into(),
                            ));
                        };
                        let (mut registry, scan) = self.scan_workspace(registry, workspace)?;
                        self.apply_harvest(&mut registry, workspace, scan)?;
                        let entry =
                            self.workspace_resolution_entry(&mut registry, workspace, &raw_path)?;
                        MergeResolution::Entry(entry)
                    }
                };
                let updated = self.repo.merge_resolve(&id, &raw_path, resolution)?;
                Ok(serde_json::to_value(plan_dto(self.repo.store(), &updated)?)?)
            }
            Request::MergeAbort { plan } => {
                let id = parse_hash_field("plan", plan)?;
                let aborted = self.repo.merge_abort(&id)?;
                Ok(json!({"plan": plan, "aborted": aborted}))
            }
            Request::MergeCommit {
                plan,
                agent,
                task,
                turn,
                tool_call,
                label,
            } => {
                let id = parse_hash_field("plan", plan)?;
                let provenance = provenance_from(
                    agent.clone(),
                    task.clone(),
                    *turn,
                    tool_call.clone(),
                    label.clone(),
                )?;
                let target = self.repo.merge_status(&id)?.target_branch;
                let published = self.repo.merge_commit_with_provenance(&id, &provenance)?;
                let (refreshed, refresh_error) =
                    match registry.refresh_branch_slots(&self.repo, &target, None) {
                        Ok(refreshed) => (refreshed, Value::Null),
                        Err(error) => (Vec::new(), json!(error.to_string())),
                    };
                Ok(json!({
                    "root": hex(&published.root),
                    "commit": hex(&published.commit),
                    "branch": target,
                    "refreshed": refreshed,
                    "refresh_error": refresh_error,
                }))
            }
            Request::RebaseStart {
                workspace,
                onto,
                expected_head,
                allow_rewrite,
            } => {
                if !allow_rewrite {
                    return Err(invalid(
                        "rebase requires explicit allow_rewrite; use merge for shared history".into(),
                    ));
                }
                let expected = parse_hash_field("expected_head", expected_head)?;
                let slot = registry.slot_mut(workspace)?;
                if let Attached::Host(host) = slot.attached.as_ref() {
                    host.lock().ensure_current()?;
                    host.lock().harvest()?;
                }
                if slot.attached.with_ws(|ws| ws.tree().has_pending_delta()) {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "agentvfs: rebase requires a clean workspace; commit or refresh first",
                    ));
                }
                let branch = slot.attached.branch().to_string();
                let onto = match self.repo.store().read_ref(onto).map_err(map_cas)? {
                    Some(head) => head,
                    None => parse_hash_field("onto", onto)?,
                };
                let outcome = self.repo.rebase_start(&branch, onto, expected)?;
                let result = rebase_outcome_dto(self.repo.store(), &outcome)?;
                let refreshed = if matches!(outcome, crate::rebase::RebaseOutcome::Completed(_)) {
                    registry.refresh_branch_slots(&self.repo, &branch, None)?
                } else {
                    Vec::new()
                };
                Ok(json!({"outcome": result, "refreshed": refreshed}))
            }
            Request::RebaseStatus { plan } => {
                let id = parse_hash_field("plan", plan)?;
                let plan = self.repo.rebase_status(&id)?;
                Ok(rebase_outcome_dto(
                    self.repo.store(),
                    &crate::rebase::RebaseOutcome::Planned(Box::new(plan)),
                )?)
            }
            Request::RebaseContinue { plan } => {
                let id = parse_hash_field("plan", plan)?;
                let branch = self.repo.rebase_status(&id)?.branch;
                let outcome = self.repo.rebase_continue(&id)?;
                let result = rebase_outcome_dto(self.repo.store(), &outcome)?;
                let refreshed = if matches!(outcome, crate::rebase::RebaseOutcome::Completed(_)) {
                    registry.refresh_branch_slots(&self.repo, &branch, None)?
                } else {
                    Vec::new()
                };
                Ok(json!({"outcome": result, "refreshed": refreshed}))
            }
            Request::RebaseAbort { plan } => {
                let id = parse_hash_field("plan", plan)?;
                Ok(json!({"plan": plan, "aborted": self.repo.rebase_abort(&id)?}))
            }
            Request::Reset { workspace, target } => {
                let target = parse_hash_field("target", target)?;
                let slot = registry.slot_mut(workspace)?;
                let branch = slot.attached.branch().to_string();
                match slot.attached.as_ref() {
                    Attached::Api(session) => {
                        let root = self
                            .repo
                            .store()
                            .tree_root_for_ref(&target)
                            .map_err(map_cas)?;
                        self.repo.reset_to_target(&branch, root, Some(target))?;
                        self.repo.workspace_refresh(session.workspace())?;
                    }
                    Attached::Host(session) => session.lock().checkout(&target)?,
                }
                Ok(json!({
                    "workspace": workspace,
                    "branch": branch,
                    "head": hex(&target),
                }))
            }
            Request::Revert {
                workspace,
                target,
                agent,
                task,
                turn,
                tool_call,
                label,
            } => {
                let target = parse_hash_field("target", target)?;
                let provenance = provenance_from(
                    agent.clone(),
                    task.clone(),
                    *turn,
                    tool_call.clone(),
                    label.clone(),
                )?;
                let slot = registry.slot_mut(workspace)?;
                let branch = slot.attached.branch().to_string();
                if let Attached::Host(host) = slot.attached.as_ref() {
                    host.lock().ensure_current()?;
                    host.lock().harvest()?;
                }
                if slot.attached.with_ws(|ws| ws.tree().has_pending_delta()) {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "agentvfs: revert requires a clean workspace; commit or refresh first",
                    ));
                }
                let published = match slot.attached.as_ref() {
                    Attached::Api(session) => session.workspace().revert(&target, &provenance)?,
                    Attached::Host(session) => {
                        let mut host = session.lock();
                        let published = host.workspace().revert(&target, &provenance)?;
                        host.refresh()?;
                        published
                    }
                };
                Ok(json!({
                    "workspace": workspace,
                    "branch": branch,
                    "root": hex(&published.root),
                    "commit": hex(&published.commit),
                }))
            }
            Request::Prune { branch } => {
                let pruned = self.repo.prune_redundant_history(branch)?;
                Ok(json!({"branch": branch, "pruned": pruned}))
            }
            Request::Checkpoint => {
                // Tier-2 durability flush under the authority's request lock:
                // drain the pending set, fsync (data before metadata), and
                // restore the set on failure so the next checkpoint retries.
                let drained = self.repo.store().drain_pending();
                let pending: Vec<Hash> = drained.iter().copied().collect();
                match self.repo.store().fsync_pending(&pending) {
                    Ok(()) => Ok(json!({"fsynced": pending.len()})),
                    Err(e) => {
                        self.repo.store().restore_pending(drained);
                        Err(map_cas(e))
                    }
                }
            }
            Request::Gc => {
                // Repository::gc carries the workspace-registry gate: any
                // live workspace with an uncommitted delta refuses loudly,
                // and pending objects are never drained to make it pass.
                self.repo.gc()?;
                Ok(json!({"gc": true}))
            }
        }
    }

    fn scan_workspace(
        &self,
        registry: std::sync::MutexGuard<'_, Registry>,
        workspace: &str,
    ) -> io::Result<(std::sync::MutexGuard<'_, Registry>, Option<DirScan>)> {
        let snapshot = {
            let slot = registry.slot(workspace)?;
            match slot.attached.as_ref() {
                Attached::Host(session) => Some(session.lock().harvest_prepare()?),
                Attached::Api(_) => None,
            }
        };
        drop(registry);
        let scan = match snapshot {
            Some(snapshot) => Some(HostWorkspace::harvest_scan(snapshot)?),
            None => None,
        };
        let registry = self.registry.lock().expect("authority registry poisoned");
        Ok((registry, scan))
    }

    fn apply_harvest(
        &self,
        registry: &mut Registry,
        workspace: &str,
        scan: Option<DirScan>,
    ) -> io::Result<()> {
        let Some(scan) = scan else {
            return Ok(());
        };
        let slot = registry.slot_mut(workspace)?;
        match slot.attached.as_ref() {
            Attached::Host(session) => {
                session.lock().harvest_apply_with_limits(scan, Some(&self.limits))?;
                Ok(())
            }
            Attached::Api(_) => Err(Attached::needs_host_dir("harvest")),
        }
    }

    fn watch(
        &self,
        mut registry: std::sync::MutexGuard<'_, Registry>,
        workspace: &str,
        known_head: Option<Hash>,
        timeout: Duration,
    ) -> io::Result<Value> {
        let branch = registry.slot(workspace)?.attached.branch().to_string();
        let deadline = Instant::now() + timeout;
        loop {
            let current = self.repo.store().read_ref(&branch).map_err(map_cas)?;
            let changed = current != known_head;
            if changed || self.should_shutdown() {
                return Ok(json!({
                    "workspace": workspace,
                    "branch": branch,
                    "head": hex_opt(current.as_ref()),
                    "changed": changed,
                }));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(json!({
                    "workspace": workspace,
                    "branch": branch,
                    "head": hex_opt(current.as_ref()),
                    "changed": false,
                }));
            }
            let (next, _) = self
                .watchers
                .wait_timeout(registry, remaining)
                .expect("agentvfs: authority watch mutex poisoned");
            registry = next;
        }
    }

    fn workspace_create(
        &self,
        registry: &mut Registry,
        id: &str,
        branch: &str,
        from: Option<&str>,
        root: Option<&str>,
    ) -> io::Result<Value> {
        if id.is_empty() {
            return Err(invalid("workspace id must not be empty".into()));
        }
        if registry.slot_index(id).is_some() {
            return Err(conflict_err(format!(
                "workspace '{id}' is already attached to this authority"
            )));
        }
        self.limits.check_workspace_count(registry.slots.len())?;
        let from = match from {
            Some(from) => Some(parse_hash_field("from", from)?),
            None => None,
        };
        let attached = match root {
            Some(root) => Attached::Host(crate::host_workspace::HostSession::new(
                HostWorkspace::create(self.repo.clone(), branch, Path::new(root), from)?,
                id,
            )),
            None => Attached::Api(crate::workspace_session::ApiSession::new(
                self.repo.workspace_create(branch, from, Deployment::Host)?,
                id,
            )),
        };
        let slot = Slot {
            id: id.to_string(),
            attached: std::sync::Arc::new(attached),
        };
        let info = registry.info_dto(&slot)?;
        registry.slots.push(slot);
        Ok(serde_json::to_value(info)?)
    }

    fn workspace_attach(
        &self,
        registry: &mut Registry,
        id: &str,
        root: Option<&str>,
        branch: Option<&str>,
        allow_stale: bool,
    ) -> io::Result<Value> {
        if id.is_empty() {
            return Err(invalid("workspace id must not be empty".into()));
        }
        if registry.slot_index(id).is_some() {
            return Err(conflict_err(format!(
                "workspace '{id}' is already attached to this authority"
            )));
        }
        self.limits.check_workspace_count(registry.slots.len())?;
        let attached = match (root, branch) {
            (Some(root), None) if allow_stale => Attached::Host(
                crate::host_workspace::HostSession::new(
                    HostWorkspace::attach_stale(self.repo.clone(), Path::new(root))?,
                    id,
                ),
            ),
            (Some(root), None) => Attached::Host(crate::host_workspace::HostSession::new(
                HostWorkspace::attach(self.repo.clone(), Path::new(root))?,
                id,
            )),
            (None, Some(branch)) => Attached::Api(crate::workspace_session::ApiSession::new(
                self.repo.workspace_attach(branch, Deployment::Host)?,
                id,
            )),
            (Some(_), Some(_)) => {
                return Err(invalid(
                    "attach takes exactly one of root (branch comes from the directory metadata) or branch"
                        .into(),
                ))
            }
            (None, None) => {
                return Err(invalid(
                    "attach requires a root directory (branch from metadata) or an explicit branch"
                        .into(),
                ))
            }
        };
        let slot = Slot {
            id: id.to_string(),
            attached: std::sync::Arc::new(attached),
        };
        let info = registry.info_dto(&slot)?;
        registry.slots.push(slot);
        Ok(serde_json::to_value(info)?)
    }

    /// Build the custom-entry payload for `resolution: "workspace"`: harvest
    /// the named host slot, then read the conflict path's live entry from the
    /// workspace overlay. Blob/Symlink ride the harvested entry verbatim; a
    /// Tree is re-rooted through [`workspace_subtree_root`] because the
    /// overlay's tree hash may be stale or ZERO. A path the directory no
    /// longer has (absent or whiteout) is a `not_found` pointing at the
    /// `delete` resolution; API-only slots and special files are rejected.
    fn workspace_resolution_entry(
        &self,
        registry: &mut Registry,
        workspace: &str,
        raw_path: &[u8],
    ) -> io::Result<Entry> {
        let slot = registry.slot_mut(workspace)?;
        let Attached::Host(_) = slot.attached.as_ref() else {
            return Err(Attached::needs_host_dir(
                "merge-resolve --resolution workspace",
            ));
        };
        slot.attached.with_ws(|ws| {
            let tree = ws.tree();
            let entry = tree.try_lookup(raw_path)?.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "agentvfs: workspace '{}' has no live entry at {:?}; \
                         use resolution 'delete' to drop the conflict path",
                        workspace,
                        String::from_utf8_lossy(raw_path)
                    ),
                )
            })?;
            match entry.kind {
                EntryKind::Blob | EntryKind::Symlink => Ok(entry),
                EntryKind::Tree => {
                    let hash = workspace_subtree_root(self.repo.store(), tree, raw_path)?;
                    Ok(Entry { hash, ..entry })
                }
                EntryKind::Deleted | EntryKind::Device | EntryKind::Fifo | EntryKind::Socket => {
                    Err(invalid(format!(
                        "workspace entry at {:?} has kind {:?}, which cannot become a merge resolution",
                        String::from_utf8_lossy(raw_path),
                        entry.kind
                    )))
                }
            }
        })
    }

    /// Fetch `source_ref` into `remotes/...` without modifying source objects
    /// or refs. Source parents (oldest → nearest) and the source store itself
    /// are opened READ-ONLY and layered; transfer creates only temporary GC
    /// pins, never a source writer lock.
    fn fetch(
        &self,
        source_store: &str,
        source_ref: &str,
        remote_ref: &str,
        source_parents: &[String],
        expected_old: Option<&str>,
        bundle: bool,
    ) -> io::Result<Value> {
        crate::remote::validate_remote_ref(remote_ref).map_err(map_cas)?;
        let expected_old = match expected_old {
            Some(hex) => Some(parse_hash_field("expected_old", hex)?),
            None => None,
        };
        let mut layer = match source_parents.first() {
            Some(oldest) => ObjectStore::new_pack_read_only(Path::new(oldest)).map_err(map_cas)?,
            None => ObjectStore::new_pack_read_only(Path::new(source_store)).map_err(map_cas)?,
        };
        for parent in source_parents.iter().skip(1) {
            layer = ObjectStore::new_pack_layered_read_only(Path::new(parent), layer)
                .map_err(map_cas)?;
        }
        let source = if source_parents.is_empty() {
            layer
        } else {
            ObjectStore::new_pack_layered_read_only(Path::new(source_store), layer)
                .map_err(map_cas)?
        };
        if bundle {
            let root = source
                .read_ref(source_ref)
                .map_err(map_cas)?
                .ok_or_else(|| invalid(format!("source ref '{source_ref}' does not exist")))?;
            let memory_stores = crate::memsnap::open_memory_layers(&source)
                .map_err(map_cas)?
                .ok_or_else(|| invalid("runtime bundle source requires a pack store".into()))?;
            let source_mem = crate::memsnap::LayeredMemoryReader::new(
                memory_stores
                    .iter()
                    .map(|store| store as &dyn crate::memsnap::MemoryRecordReader)
                    .collect(),
            )
            .map_err(map_cas)?;
            let (temporary, mut file) = RemoteTempFile::create(self.repo.store().root(), "fetch")?;
            crate::transfer::export_commit_bundle(&source, &source_mem, &root, &mut file)
                .map_err(map_cas)?;
            file.sync_all()?;
            drop(file);
            let transport = crate::transfer::FileArtifactSource::open(temporary.path()).map_err(map_cas)?;
            let mut destination_mem =
                crate::pack_store::MemStore::open(self.repo.store().root()).map_err(map_cas)?;
            // The fetch appends records, so this second MemStore on the
            // store root must hold the append epoch (the p70 rule): without
            // it its cursor is stale against a live mem half and its
            // envelopes misname their records.
            let _epoch = destination_mem.begin_append_epoch().map_err(map_cas)?;
            let outcome = crate::transfer::fetch_commit_bundle(
                self.repo.store(),
                &mut destination_mem,
                &transport,
                "",
                &root,
                remote_ref,
                expected_old,
                1,
            )
            .map_err(map_cas)?;
            drop(temporary);
            return Ok(json!({
                "commit": hex(&outcome.transfer.commit),
                "remote_ref": outcome.transfer.remote_ref,
                "objects": outcome.transfer.stats.objects,
                "bytes": outcome.transfer.stats.bytes,
                "objects_present": outcome.transfer.stats.objects_present,
                "bytes_fetched": outcome.bytes_fetched,
                "ranges_fetched": outcome.ranges_fetched,
                "runtime_refs": outcome.runtime_refs.iter().map(hex).collect::<Vec<_>>(),
            }));
        }
        let outcome = self
            .repo
            .fetch_ref(&source, source_ref, remote_ref, expected_old)?;
        Ok(serde_json::to_value(FetchDto {
            commit: hex(&outcome.commit),
            remote_ref: outcome.remote_ref,
            objects: outcome.stats.objects,
            bytes: outcome.stats.bytes,
            objects_present: outcome.stats.objects_present,
            runtime_refs: None,
        })?)
    }
    fn fetch_remote(&self, options: RemoteFetch) -> io::Result<Value> {
        validate_remote_url(&options.url)?;
        self.repo
            .store()
            .read_ref(&options.source_ref)
            .map_err(map_cas)?;
        crate::remote::validate_remote_ref(&options.remote_ref).map_err(map_cas)?;
        let expected_old = match &options.expected_old {
            Some(value) => Some(parse_hash_field("expected_old", value)?),
            None => self
                .repo
                .store()
                .read_ref(&options.remote_ref)
                .map_err(map_cas)?,
        };
        let root = remote_ref_head(&options.url, &options.source_ref)?.ok_or_else(|| {
            invalid(format!(
                "remote ref '{}' does not exist at {}",
                options.source_ref, options.url
            ))
        })?;
        let artifact_url = format!(
            "{}/v1/{}/{}",
            options.url.trim_end_matches('/'),
            if options.bundle { "bundles" } else { "artifacts" },
            hex(&root)
        );
        let transport = crate::transfer::HttpArtifactSource {
            base: artifact_url,
            proxy: options.proxy.clone(),
            token: remote_token(),
            task_id: Some(format!(
                "agentvfs:{}:{}",
                if options.bundle { "avpb1" } else { "avpa1" },
                hex(&root)
            )),
            scheduling_policy: options.scheduling_policy.clone(),
        };
        if options.bundle {
            let mut destination_mem =
                crate::pack_store::MemStore::open(self.repo.store().root()).map_err(map_cas)?;
            // The fetch appends records, so this second MemStore on the
            // store root must hold the append epoch (the p70 rule): without
            // it its cursor is stale against a live mem half and its
            // envelopes misname their records.
            let _epoch = destination_mem.begin_append_epoch().map_err(map_cas)?;
            let outcome = crate::transfer::fetch_commit_bundle(
                self.repo.store(),
                &mut destination_mem,
                &transport,
                "",
                &root,
                &options.remote_ref,
                expected_old,
                options.min_run_bytes.unwrap_or(1),
            )
            .map_err(map_cas)?;
            return Ok(json!({
                "commit": hex(&outcome.transfer.commit),
                "remote_ref": outcome.transfer.remote_ref,
                "objects": outcome.transfer.stats.objects,
                "bytes": outcome.transfer.stats.bytes,
                "objects_present": outcome.transfer.stats.objects_present,
                "bytes_fetched": outcome.bytes_fetched,
                "ranges_fetched": outcome.ranges_fetched,
                "runtime_refs": outcome.runtime_refs.iter().map(hex).collect::<Vec<_>>(),
            }));
        }
        let outcome = crate::transfer::fetch_commit_artifact(
            self.repo.store(),
            &transport,
            "",
            &root,
            &options.remote_ref,
            expected_old,
            options.min_run_bytes.unwrap_or(1),
        )
        .map_err(map_cas)?;
        Ok(serde_json::to_value(ArtifactFetchDto::new(outcome))?)
    }

    fn pull_remote(
        &self,
        workspace: &str,
        options: RemoteFetch,
        provenance: CommitProvenance,
    ) -> io::Result<Value> {
        let remote_ref = options.remote_ref.clone();
        let fetch = self.fetch_remote(options)?;
        let mut registry = self
            .registry
            .lock()
            .expect("agentvfs: authority registry poisoned");
        let plan = {
            let slot = registry.slot_mut(workspace)?;
            if let Attached::Host(host) = slot.attached.as_ref() {
                host.lock().ensure_current()?;
                host.lock().harvest()?;
            }
            if slot.attached.with_ws(|ws| ws.tree().has_pending_delta()) {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "agentvfs: pull requires a clean target workspace; commit first",
                ));
            }
            let branch = slot.attached.branch();
            self.repo.merge_plan_with_context(
                &remote_ref,
                &branch,
                &self.merge_context(),
            )?
        };
        let plan_value = serde_json::to_value(plan_dto(self.repo.store(), &plan)?)?;
        if plan.status == MergePlanStatus::Open {
            return Ok(json!({
                "fetch": fetch,
                "plan": plan_value,
                "merged": false,
            }));
        }
        let published = self
            .repo
            .merge_commit_with_provenance(&plan.id, &provenance)?;
        let (refreshed, refresh_error) =
            match registry.refresh_branch_slots(&self.repo, &plan.target_branch, None) {
                Ok(refreshed) => (refreshed, Value::Null),
                Err(error) => (Vec::new(), json!(error.to_string())),
            };
        Ok(json!({
            "fetch": fetch,
            "plan": plan_value,
            "merged": true,
            "merge": {
                "root": hex(&published.root),
                "commit": hex(&published.commit),
                "branch": plan.target_branch,
                "refreshed": refreshed,
                "refresh_error": refresh_error,
            },
        }))
    }

    fn push_remote(
        &self,
        url: &str,
        source_ref: &str,
        target_ref: &str,
        expected_old: Option<&str>,
        operation_id: &str,
        bundle: bool,
    ) -> io::Result<Value> {
        validate_remote_url(url)?;
        if operation_id.is_empty() || operation_id.len() > 128 {
            return Err(invalid(
                "push operation_id must contain 1..=128 bytes".into(),
            ));
        }
        let root = self
            .repo
            .store()
            .read_ref(source_ref)
            .map_err(map_cas)?
            .ok_or_else(|| invalid(format!("source ref '{source_ref}' does not exist")))?;
        validate_push_target_ref(target_ref)?;
        self.repo.store().read_ref(target_ref).map_err(map_cas)?;
        let expected_old = match expected_old {
            Some(value) => Some(parse_hash_field("expected_old", value)?),
            None => remote_ref_head(url, target_ref)?,
        };
        let (temporary, mut file) = RemoteTempFile::create(self.repo.store().root(), "push")?;
        let export = if bundle {
            let source_mem = crate::pack_store::MemStore::open(self.repo.store().root()).map_err(map_cas)?;
            let outcome = crate::transfer::export_commit_bundle(
                self.repo.store(),
                &source_mem,
                &root,
                &mut file,
            )
            .map_err(map_cas)?;
            json!({
                "objects": outcome.fs.stats.objects,
                "bytes": outcome.fs.stats.bytes,
                "artifact_bytes": outcome.bundle_bytes,
                "runtime_refs": outcome.runtime_refs.iter().map(hex).collect::<Vec<_>>(),
            })
        } else {
            let outcome = crate::transfer::export_commit_artifact(self.repo.store(), &root, &mut file)
                .map_err(map_cas)?;
            json!({
                "objects": outcome.stats.objects,
                "bytes": outcome.stats.bytes,
                "artifact_bytes": outcome.artifact_bytes,
            })
        };
        file.sync_all()?;
        drop(file);
        let mut headers = vec![
            ("X-AgentVFS-Root".into(), hex(&root)),
            ("X-AgentVFS-Target-Ref".into(), target_ref.into()),
            (
                "X-AgentVFS-Expected-Old".into(),
                expected_old.map(|value| hex(&value)).unwrap_or_default(),
            ),
            ("X-AgentVFS-Operation-Id".into(), operation_id.into()),
        ];
        if bundle {
            headers.push(("X-AgentVFS-Bundle".into(), "1".into()));
        }
        let response = http_json_request(
            "POST",
            &format!("{}/v1/push", url.trim_end_matches('/')),
            &headers,
            Some(temporary.path()),
        )?;
        drop(temporary);
        Ok(json!({
            "source_ref": source_ref,
            "target_ref": target_ref,
            "commit": hex(&root),
            "operation_id": operation_id,
            "export": export,
            "remote": response,
        }))
    }

    fn import_pushed_artifact(
        &self,
        root: &Hash,
        target_ref: &str,
        expected_old: Option<Hash>,
        path: &Path,
        bundle: bool,
    ) -> io::Result<Value> {
        validate_push_target_ref(target_ref)?;
        self.repo.store().read_ref(target_ref).map_err(map_cas)?;
        if self.repo.store().read_ref(target_ref).map_err(map_cas)? == Some(*root) {
            return Ok(serde_json::to_value(ArtifactFetchDto {
                commit: hex(root),
                remote_ref: target_ref.into(),
                objects: 0,
                bytes: 0,
                objects_present: 0,
                bytes_fetched: 0,
                ranges_fetched: 0,
                idempotent: Some(true),
                runtime_refs: None,
            })?);
        }
        let transport = crate::transfer::FileArtifactSource::open(path).map_err(map_cas)?;
        let mut value = if bundle {
            if let Some(old) = expected_old {
                if old != *root && !crate::merge::is_ancestor(self.repo.store(), &old, root).map_err(map_cas)? {
                    return Err(conflict_err(format!(
                        "push target '{target_ref}' is not a fast-forward from {old}"
                    )));
                }
            }
            let mut destination_mem =
                crate::pack_store::MemStore::open(self.repo.store().root()).map_err(map_cas)?;
            // The fetch appends records, so this second MemStore on the
            // store root must hold the append epoch (the p70 rule): without
            // it its cursor is stale against a live mem half and its
            // envelopes misname their records.
            let _epoch = destination_mem.begin_append_epoch().map_err(map_cas)?;
            let outcome = crate::transfer::fetch_commit_bundle(
                self.repo.store(),
                &mut destination_mem,
                &transport,
                "",
                root,
                target_ref,
                expected_old,
                1,
            )
            .map_err(map_cas)?;
            json!({
                "commit": hex(&outcome.transfer.commit),
                "remote_ref": outcome.transfer.remote_ref,
                "objects": outcome.transfer.stats.objects,
                "bytes": outcome.transfer.stats.bytes,
                "objects_present": outcome.transfer.stats.objects_present,
                "bytes_fetched": outcome.bytes_fetched,
                "ranges_fetched": outcome.ranges_fetched,
                "runtime_refs": outcome.runtime_refs.iter().map(hex).collect::<Vec<_>>(),
            })
        } else {
            let outcome = crate::transfer::push_commit_artifact(
                self.repo.store(),
                &transport,
                "",
                root,
                target_ref,
                expected_old,
            )
            .map_err(map_cas)?;
            serde_json::to_value(ArtifactFetchDto::new(outcome))?
        };
        let mut registry = self
            .registry
            .lock()
            .expect("agentvfs: authority registry poisoned");
        let (refreshed, refresh_error) =
            match registry.refresh_branch_slots(&self.repo, target_ref, None) {
                Ok(refreshed) => (refreshed, Value::Null),
                Err(error) => (Vec::new(), json!(error.to_string())),
            };
        value["refreshed"] = json!(refreshed);
        value["refresh_error"] = refresh_error;
        Ok(value)
    }
}

fn status_value(attached: &Attached, harvest: bool) -> io::Result<Value> {
    match attached {
        Attached::Api(session) => {
            if harvest {
                return Err(Attached::needs_host_dir("status --harvest"));
            }
            let WorkspaceStatus { status, .. } = session.workspace().status()?;
            Ok(json!({
                "deployment": "host",
                "branch": status.branch,
                "head": hex_opt(status.head.as_ref()),
                "dirty": DirtyOps(status.dirty),
            }))
        }
        Attached::Host(session) => {
            let mut host = session.lock();
            let status = if harvest {
                host.harvest_status()?
            } else {
                host.status()?
            };
            Ok(json!({
                "deployment": "host",
                "branch": status.branch,
                "head": hex_opt(status.head.as_ref()),
                "materialized_head": hex_opt(status.materialized_head.as_ref()),
                "committed_head": hex_opt(status.committed_head.as_ref()),
                "stale": status.stale,
                "tree": {
                    "branch": status.tree.branch,
                    "head": hex_opt(status.tree.head.as_ref()),
                    "dirty": DirtyOps(status.tree.dirty),
                },
            }))
        }
    }
}

fn show_value(details: &CommitDetails) -> io::Result<Value> {
    let entries: Vec<EntryDto> = details
        .entries
        .iter()
        .map(|(path, entry)| entry_dto(path, entry))
        .collect();
    Ok(json!({
        "commit": summary_dto(&details.summary),
        "entries": entries,
        "diff": DirtyOps(details.diff.clone()),
    }))
}

/// Recompute the subtree hash at `path` from the workspace overlay's live
/// entries. The overlay's Tree entry hash must never be trusted here:
/// harvest carries an unchanged directory's hash forward even when a file
/// below it was edited in place (the directory's own mtime is part of its
/// attrs, file content is not), so the hash can be genuinely stale, and new
/// or metadata-changed directories carry ZERO_HASH until the next
/// serialize. The live descendants are therefore re-rooted into a fresh
/// temporary WorkingTree and `serialize_working_tree_v2` recomputes every
/// directory hash bottom-up; a childless directory serializes to the
/// explicit empty root tree.
fn workspace_subtree_root(
    store: &ObjectStore,
    tree: &WorkingTree,
    path: &[u8],
) -> io::Result<Hash> {
    let mut prefix = path.to_vec();
    prefix.push(b'/');
    let subtree = WorkingTree::new();
    tree.try_for_each(&mut |descendant, entry| {
        if let Some(suffix) = descendant.strip_prefix(prefix.as_slice()) {
            let mut relative = b"/".to_vec();
            relative.extend_from_slice(suffix);
            subtree.upsert(&relative, *entry);
        }
    })?;
    let mut written = Vec::new();
    crate::tree_serialize::serialize_working_tree_v2(&subtree, store, &mut written, None)
        .map_err(map_cas)
}

// ---------------------------------------------------------------------------
// socket serving
// ---------------------------------------------------------------------------

static NEXT_REMOTE_TEMP_ID: AtomicU64 = AtomicU64::new(1);

struct RemoteTempFile {
    path: PathBuf,
}

impl RemoteTempFile {
    fn create(store_root: &Path, kind: &str) -> io::Result<(Self, std::fs::File)> {
        let directory = store_root.join("artifacts");
        std::fs::create_dir_all(&directory)?;
        let path = directory.join(format!(
            ".{kind}-{}-{}.tmp",
            std::process::id(),
            NEXT_REMOTE_TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        Ok((Self { path }, file))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for RemoteTempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn remote_token() -> Option<String> {
    std::env::var("AGENTVFS_REMOTE_TOKEN")
        .ok()
        .filter(|value| !value.is_empty())
}

fn validate_remote_url(url: &str) -> io::Result<()> {
    if !(url.starts_with("http://") || url.starts_with("https://"))
        || !url.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
    {
        return Err(invalid(
            "remote URL must be an absolute HTTP(S) URL without whitespace".into(),
        ));
    }
    Ok(())
}

fn wire_error_kind(kind: &str) -> io::ErrorKind {
    match kind {
        "would_block" | "conflict" => io::ErrorKind::WouldBlock,
        "not_found" => io::ErrorKind::NotFound,
        "invalid_input" => io::ErrorKind::InvalidInput,
        "permission_denied" => io::ErrorKind::PermissionDenied,
        _ => io::ErrorKind::Other,
    }
}

fn response_result(status: u16, body: &str) -> io::Result<Value> {
    let value = serde_json::from_str::<Value>(body)
        .unwrap_or_else(|_| json!({"ok": false, "error": {"kind": "io", "message": body}}));
    if !(200..300).contains(&status) || value["ok"] != Value::Bool(true) {
        let kind = value["error"]["kind"].as_str().unwrap_or("io");
        let message = value["error"]["message"]
            .as_str()
            .unwrap_or("remote request failed");
        return Err(io::Error::new(
            wire_error_kind(kind),
            format!("remote HTTP {status}: {message}"),
        ));
    }
    Ok(value["result"].clone())
}

fn http_json_request(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&Path>,
) -> io::Result<Value> {
    validate_remote_url(url)?;
    let mut cmd = std::process::Command::new("curl");
    cmd.arg("-sS")
        .arg("--max-time")
        .arg("300")
        .arg("--config")
        .arg("-")
        .arg("--noproxy")
        .arg("*")
        .arg("--request")
        .arg(method)
        .arg("--write-out")
        .arg("\n%{http_code}")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(path) = body {
        cmd.arg("--data-binary").arg(format!("@{}", path.display()));
    }
    cmd.arg(url);
    let mut child = cmd.spawn()?;
    let mut config = String::new();
    let token = remote_token();
    if token
        .as_ref()
        .is_some_and(|token| !token.bytes().all(|byte| (0x20..=0x7e).contains(&byte)))
    {
        return Err(invalid(
            "AGENTVFS_REMOTE_TOKEN must be printable ASCII".into(),
        ));
    }
    if let Some(token) = &token {
        config.push_str(&format!(
            "header = \"X-AgentVFS-Token: {}\"\n",
            token.replace('\\', "\\\\").replace('"', "\\\"")
        ));
    }
    if body.is_some() {
        config.push_str("header = \"Content-Type: application/octet-stream\"\n");
    }
    for (name, value) in headers {
        if !name.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
            || !value.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
        {
            return Err(invalid(
                "remote HTTP headers must be printable ASCII".into(),
            ));
        }
        config.push_str(&format!(
            "header = \"{name}: {}\"\n",
            value.replace('\\', "\\\\").replace('"', "\\\"")
        ));
    }
    child
        .stdin
        .take()
        .expect("curl stdin")
        .write_all(config.as_bytes())?;
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "curl {method} {url}: {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|_| invalid("remote control response is not UTF-8".into()))?;
    let (body, status) = text
        .rsplit_once('\n')
        .ok_or_else(|| invalid("remote control response has no HTTP status".into()))?;
    let status = status
        .trim()
        .parse::<u16>()
        .map_err(|_| invalid("remote returned an invalid HTTP status".into()))?;
    response_result(status, body)
}

fn validate_push_target_ref(target_ref: &str) -> io::Result<()> {
    if target_ref.starts_with("history/") || target_ref.starts_with("remotes/") {
        return Err(invalid(
            "push target must be a branch, not a reserved retention/tracking ref".into(),
        ));
    }
    Ok(())
}

fn remote_ref_head(url: &str, source_ref: &str) -> io::Result<Option<Hash>> {
    let result = http_json_request(
        "GET",
        &format!("{}/v1/refs/{source_ref}", url.trim_end_matches('/')),
        &[],
        None,
    )?;
    match result["head"].as_str() {
        Some(value) => parse_hash_field("remote head", value).map(Some),
        None => Ok(None),
    }
}

pub struct ServeConfig {
    pub store_root: PathBuf,
    pub socket_path: PathBuf,
    pub http_listen: Option<SocketAddr>,
    pub remote_token: Option<String>,
}

const MAX_HTTP_HEAD_BYTES: usize = 64 * 1024;
const MAX_REMOTE_ARTIFACT_BYTES: u64 = 16 * 1024 * 1024 * 1024;

fn constant_time_token_eq(actual: &[u8], expected: &[u8]) -> bool {
    let mut difference = actual.len() ^ expected.len();
    let length = actual.len().max(expected.len());
    for index in 0..length {
        let a = actual.get(index).copied().unwrap_or(0);
        let b = expected.get(index).copied().unwrap_or(0);
        difference |= (a ^ b) as usize;
    }
    difference == 0
}

fn read_http_head(stream: &mut TcpStream) -> io::Result<(String, Vec<u8>)> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            return Err(invalid("HTTP client closed before its headers".into()));
        }
        bytes.extend_from_slice(&buffer[..read]);
        if let Some(position) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            let head_end = position + 4;
            let head = String::from_utf8(bytes[..head_end].to_vec())
                .map_err(|_| invalid("HTTP headers are not UTF-8".into()))?;
            return Ok((head, bytes[head_end..].to_vec()));
        }
        if bytes.len() > MAX_HTTP_HEAD_BYTES {
            return Err(invalid("HTTP request headers exceed 64 KiB".into()));
        }
    }
}

fn http_status_for_error(error: &io::Error) -> u16 {
    match error.kind() {
        io::ErrorKind::PermissionDenied => 403,
        io::ErrorKind::NotFound => 404,
        io::ErrorKind::WouldBlock | io::ErrorKind::AlreadyExists => 409,
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => 400,
        _ => 500,
    }
}

fn write_http_json<T: serde::Serialize>(
    stream: &mut TcpStream,
    status: u16,
    value: T,
) -> io::Result<()> {
    let body = serde_json::to_vec(&value)?;
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        416 => "Range Not Satisfiable",
        _ => "Internal Server Error",
    };
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(&body)?;
    stream.flush()
}

fn write_http_error(stream: &mut TcpStream, error: &io::Error) {
    let status = http_status_for_error(error);
    let _ = write_http_json(
        stream,
        status,
        Response::err(error_kind(error), &error.to_string()),
    );
}

fn ensure_remote_artifact(
    authority: &Authority,
    artifact_lock: &Mutex<()>,
    root: &Hash,
) -> io::Result<PathBuf> {
    let directory = authority.repo.store().root().join("artifacts");
    std::fs::create_dir_all(&directory)?;
    let final_path = directory.join(format!("{}.avpa", hex(root)));
    if final_path.exists() {
        return Ok(final_path);
    }
    let _guard = artifact_lock
        .lock()
        .expect("agentvfs: artifact export mutex poisoned");
    if final_path.exists() {
        return Ok(final_path);
    }
    let (temporary, mut file) = RemoteTempFile::create(authority.repo.store().root(), "origin")?;
    crate::transfer::export_commit_artifact(authority.repo.store(), root, &mut file)
        .map_err(map_cas)?;
    file.sync_all()?;
    drop(file);
    match std::fs::hard_link(temporary.path(), &final_path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && final_path.exists() => {}
        Err(error) => return Err(error),
    }
    Ok(final_path)
}

fn ensure_remote_bundle(
    authority: &Authority,
    artifact_lock: &Mutex<()>,
    root: &Hash,
) -> io::Result<PathBuf> {
    let directory = authority.repo.store().root().join("artifacts").join("bundles");
    std::fs::create_dir_all(&directory)?;
    let final_path = directory.join(format!("{}.avpb", hex(root)));
    if final_path.exists() {
        return Ok(final_path);
    }
    let _guard = artifact_lock
        .lock()
        .expect("agentvfs: artifact export mutex poisoned");
    if final_path.exists() {
        return Ok(final_path);
    }
    let (temporary, mut file) = RemoteTempFile::create(authority.repo.store().root(), "bundle")?;
    let source_mem = crate::pack_store::MemStore::open(authority.repo.store().root()).map_err(map_cas)?;
    crate::transfer::export_commit_bundle(authority.repo.store(), &source_mem, root, &mut file)
        .map_err(map_cas)?;
    file.sync_all()?;
    drop(file);
    match std::fs::hard_link(temporary.path(), &final_path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && final_path.exists() => {}
        Err(error) => return Err(error),
    }
    Ok(final_path)
}

fn parse_http_range(value: &str, total: u64) -> io::Result<(u64, u64)> {
    let range = value
        .trim()
        .strip_prefix("bytes=")
        .ok_or_else(|| invalid("only a single bytes= Range is supported".into()))?;
    let (start, end) = range
        .split_once('-')
        .ok_or_else(|| invalid("invalid HTTP Range".into()))?;
    let start = start
        .parse::<u64>()
        .map_err(|_| invalid("invalid HTTP Range start".into()))?;
    let end = if end.is_empty() {
        total.saturating_sub(1)
    } else {
        end.parse::<u64>()
            .map_err(|_| invalid("invalid HTTP Range end".into()))?
    };
    if start >= total || end < start || end >= total {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "HTTP Range is outside the artifact",
        ));
    }
    Ok((start, end - start + 1))
}

fn write_artifact_response(
    stream: &mut TcpStream,
    path: &Path,
    range: Option<&str>,
    head_only: bool,
) -> io::Result<()> {
    let mut file = std::fs::File::open(path)?;
    let total = file.metadata()?.len();
    let (status, offset, length) = match range {
        Some(value) => {
            let (offset, length) = parse_http_range(value, total)?;
            (206, offset, length)
        }
        None => (200, 0, total),
    };
    let reason = if status == 206 {
        "Partial Content"
    } else {
        "OK"
    };
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {length}\r\nAccept-Ranges: bytes\r\nCache-Control: public, max-age=31536000, immutable\r\nConnection: close\r\n"
    )?;
    if status == 206 {
        let end = offset + length - 1;
        write!(stream, "Content-Range: bytes {offset}-{end}/{total}\r\n")?;
    }
    write!(stream, "\r\n")?;
    if !head_only {
        file.seek(std::io::SeekFrom::Start(offset))?;
        std::io::copy(&mut file.take(length), stream)?;
    }
    eprintln!(
        "AVC_ARTIFACT_SERVE path={} offset={offset} length={length} body_bytes={} total={total}",
        path.display(),
        if head_only { 0 } else { length },
    );
    stream.flush()
}

fn handle_http_connection(
    mut stream: TcpStream,
    authority: &Authority,
    token: &str,
    artifact_lock: &Mutex<()>,
) {
    let result = (|| -> io::Result<()> {
        stream.set_read_timeout(Some(CONNECTION_TIMEOUT))?;
        stream.set_write_timeout(Some(CONNECTION_TIMEOUT))?;
        let (head, initial_body) = read_http_head(&mut stream)?;
        let mut lines = head.lines();
        let request = lines
            .next()
            .ok_or_else(|| invalid("empty HTTP request".into()))?;
        let mut request_parts = request.split_whitespace();
        let method = request_parts.next().unwrap_or_default();
        let target = request_parts.next().unwrap_or_default();
        let mut headers = BTreeMap::new();
        for line in lines {
            let line = line.trim_end_matches('\r');
            if line.is_empty() {
                continue;
            }
            let (name, value) = line
                .split_once(':')
                .ok_or_else(|| invalid("invalid HTTP header".into()))?;
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
        let supplied = headers
            .get("x-agentvfs-token")
            .map(String::as_bytes)
            .unwrap_or_default();
        if !constant_time_token_eq(supplied, token.as_bytes()) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "remote authentication failed",
            ));
        }
        let target = target.split('?').next().unwrap_or(target);
        if let Some(source_ref) = target.strip_prefix("/v1/refs/") {
            if method != "GET" {
                return Err(invalid("remote refs require GET".into()));
            }
            let head = authority
                .repo
                .store()
                .read_ref(source_ref)
                .map_err(map_cas)?;
            return write_http_json(
                &mut stream,
                200,
                Response::ok(json!({
                    "ref": source_ref,
                    "head": hex_opt(head.as_ref()),
                })),
            );
        }
        if let Some(root) = target.strip_prefix("/v1/bundles/") {
            if method != "GET" && method != "HEAD" {
                return Err(invalid("bundles require GET or HEAD".into()));
            }
            let root = parse_hash_field("bundle root", root)?;
            let path = ensure_remote_bundle(authority, artifact_lock, &root)?;
            return write_artifact_response(
                &mut stream,
                &path,
                headers.get("range").map(String::as_str),
                method == "HEAD",
            );
        }
        if let Some(root) = target.strip_prefix("/v1/artifacts/") {
            if method != "GET" && method != "HEAD" {
                return Err(invalid("artifacts require GET or HEAD".into()));
            }
            let root = parse_hash_field("artifact root", root)?;
            let path = ensure_remote_artifact(authority, artifact_lock, &root)?;
            return write_artifact_response(
                &mut stream,
                &path,
                headers.get("range").map(String::as_str),
                method == "HEAD",
            );
        }
        if target == "/v1/push" {
            if method != "POST" {
                return Err(invalid("push requires POST".into()));
            }
            let content_length = headers
                .get("content-length")
                .ok_or_else(|| invalid("push requires Content-Length".into()))?
                .parse::<u64>()
                .map_err(|_| invalid("invalid push Content-Length".into()))?;
            if content_length == 0 || content_length > MAX_REMOTE_ARTIFACT_BYTES {
                return Err(invalid(format!(
                    "push artifact length is outside 1..={MAX_REMOTE_ARTIFACT_BYTES}"
                )));
            }
            let root = parse_hash_field(
                "push root",
                headers
                    .get("x-agentvfs-root")
                    .ok_or_else(|| invalid("push requires X-AgentVFS-Root".into()))?,
            )?;
            let target_ref = headers
                .get("x-agentvfs-target-ref")
                .ok_or_else(|| invalid("push requires X-AgentVFS-Target-Ref".into()))?;
            let expected_old = match headers.get("x-agentvfs-expected-old") {
                Some(value) if !value.is_empty() => Some(parse_hash_field("expected_old", value)?),
                _ => None,
            };
            let operation_id = headers
                .get("x-agentvfs-operation-id")
                .cloned()
                .unwrap_or_default();
            let (temporary, mut file) =
                RemoteTempFile::create(authority.repo.store().root(), "upload")?;
            if initial_body.len() as u64 > content_length {
                return Err(invalid("push body exceeds Content-Length".into()));
            }
            file.write_all(&initial_body)?;
            let remaining = content_length - initial_body.len() as u64;
            std::io::copy(&mut (&mut stream).take(remaining), &mut file)?;
            let received = file.metadata()?.len();
            if received != content_length {
                return Err(invalid(format!(
                    "push body ended at {received} bytes, expected {content_length}"
                )));
            }
            file.sync_all()?;
            drop(file);
            let bundle = match headers.get("x-agentvfs-bundle").map(String::as_str) {
                Some("1") => true,
                Some("0") | None => false,
                Some(_) => return Err(invalid("X-AgentVFS-Bundle must be 0 or 1".into())),
            };
            let result = authority.import_pushed_artifact(
                &root,
                target_ref,
                expected_old,
                temporary.path(),
                bundle,
            );
            authority.watchers.notify_all();
            let mut result = result?;
            result["operation_id"] = json!(operation_id);
            return write_http_json(&mut stream, 200, Response::ok(result));
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "unknown remote endpoint",
        ))
    })();
    if let Err(error) = result {
        write_http_error(&mut stream, &error);
    }
}

fn wait_listener_readable(listener: &impl AsRawFd) -> io::Result<()> {
    let mut descriptor = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let result = unsafe { libc::poll(&mut descriptor, 1, 100) };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        return Ok(());
    }
}

struct HttpWorkerPool {
    tx: Option<std::sync::mpsc::SyncSender<TcpStream>>,
    handles: Vec<std::thread::JoinHandle<()>>,
}

impl HttpWorkerPool {
    fn new(
        workers: usize,
        authority: Arc<Authority>,
        token: String,
        artifact_lock: Arc<Mutex<()>>,
    ) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<TcpStream>(workers * 4);
        let rx = Arc::new(Mutex::new(rx));
        let mut handles = Vec::with_capacity(workers);
        for index in 0..workers {
            let rx = Arc::clone(&rx);
            let authority = Arc::clone(&authority);
            let token = token.clone();
            let artifact_lock = Arc::clone(&artifact_lock);
            handles.push(
                std::thread::Builder::new()
                    .name(format!("agentvfs-http-{index}"))
                    .spawn(move || loop {
                        let stream = {
                            let rx = rx.lock().expect("authority HTTP job queue");
                            rx.recv()
                        };
                        let Ok(stream) = stream else { break };
                        handle_http_connection(stream, &authority, &token, &artifact_lock);
                    })
                    .expect("spawn authority HTTP worker"),
            );
        }
        Self {
            tx: Some(tx),
            handles,
        }
    }

    fn execute(&self, stream: TcpStream) -> Result<(), TcpStream> {
        self.tx
            .as_ref()
            .expect("HTTP pool alive")
            .send(stream)
            .map_err(|error| error.0)
    }

    fn shutdown(mut self) {
        self.tx = None;
        for handle in self.handles {
            let _ = handle.join();
        }
    }
}

fn serve_http(listener: TcpListener, authority: Arc<Authority>, token: String) -> io::Result<()> {
    listener.set_nonblocking(true)?;
    let artifact_lock = Arc::new(Mutex::new(()));
    let pool = HttpWorkerPool::new(authority_workers(), Arc::clone(&authority), token, artifact_lock);
    loop {
        if authority.should_shutdown() {
            break;
        }
        wait_listener_readable(&listener)?;
        match listener.accept() {
            Ok((stream, _)) => {
                if pool.execute(stream).is_err() {
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                continue;
            }
            Err(error) => {
                pool.shutdown();
                return Err(error);
            }
        }
    }
    pool.shutdown();
    Ok(())
}

/// Bind the authority socket. A live authority on the same path is a `conflict`
/// error; a STALE socket file (dead listener) is removed and rebound.
fn bind_socket(path: &Path) -> io::Result<UnixListener> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match UnixListener::bind(path) {
        Ok(listener) => Ok(listener),
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            match UnixStream::connect(path) {
                // A live authority answers; never steal its socket.
                Ok(_) => Err(conflict_err(format!(
                    "another authority is already serving on socket {}",
                    path.display()
                ))),
                // Nobody answers: the socket file is stale wreckage.
                Err(_) => {
                    std::fs::remove_file(path)?;
                    UnixListener::bind(path)
                }
            }
        }
        Err(e) => Err(e),
    }
}

/// What one entry of the acceptor's poll set is.
#[derive(Clone, Copy)]
enum PollSlot {
    Wake,
    Listener,
    Conn(usize),
}

/// One open connection: its read side, the bytes received so far, and
/// whether a worker is executing a request for it.
struct Connection {
    stream: UnixStream,
    pending: Vec<u8>,
    busy: bool,
    last_activity: Instant,
}

/// A request handed to a worker: the line, a write side for the answer,
/// and whether the connection stays open afterwards.
struct Job {
    id: usize,
    line: String,
    stream: UnixStream,
    keepalive: bool,
}

/// The bounded worker pool. An idle connection sits in the acceptor's
/// poll set and costs no thread, and every handle is joined at shutdown —
/// the old shape spawned one thread per connection and kept its
/// `JoinHandle` until the process exited.
struct WorkerPool {
    tx: Option<std::sync::mpsc::SyncSender<Job>>,
    handles: Vec<std::thread::JoinHandle<()>>,
}

impl WorkerPool {
    fn new(
        workers: usize,
        authority: Arc<Authority>,
        done: std::sync::mpsc::Sender<(usize, bool)>,
        wake: std::os::unix::io::RawFd,
    ) -> WorkerPool {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Job>(workers * 4);
        let rx = Arc::new(std::sync::Mutex::new(rx));
        let mut handles = Vec::with_capacity(workers);
        for index in 0..workers {
            let rx = Arc::clone(&rx);
            let authority = Arc::clone(&authority);
            let done = done.clone();
            handles.push(
                std::thread::Builder::new()
                    .name(format!("agentvfs-authority-{index}"))
                    .spawn(move || loop {
                        let job = {
                            let rx = rx.lock().expect("authority job queue");
                            rx.recv()
                        };
                        let Ok(job) = job else { break };
                        let mut stream = job.stream;
                        write_response(&mut stream, &authority.handle_line(&job.line));
                        let _ = done.send((job.id, job.keepalive));
                        if wake >= 0 {
                            // Wake the acceptor's poll: the channel itself is
                            // not pollable, and without this a request that
                            // arrives right after a reply waits for the poll
                            // timeout before the connection is polled again.
                            let one: u64 = 1;
                            // SAFETY: eventfd wants an 8-byte counter.
                            unsafe { libc::write(wake, (&one as *const u64).cast(), 8) };
                        }
                    })
                    .expect("spawn authority worker"),
            );
        }
        WorkerPool {
            tx: Some(tx),
            handles,
        }
    }

    /// Hand a request to a worker. `false` when the queue is full: the
    /// acceptor keeps the bytes and retries on the next poll.
    fn try_execute(&self, job: Job) -> bool {
        match self.tx.as_ref().expect("pool alive").try_send(job) {
            Ok(()) => true,
            Err(std::sync::mpsc::TrySendError::Full(_)) => false,
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => false,
        }
    }

    /// Drop the queue and join every worker.
    fn shutdown(mut self) {
        self.tx = None;
        for handle in self.handles {
            let _ = handle.join();
        }
    }
}

/// Worker threads for request execution. `AGENTVFS_AUTHORITY_WORKERS`,
/// default the available parallelism capped at 16. Idle connections cost no
/// thread, so this bounds CPU, not connectivity.
fn authority_workers() -> usize {
    std::env::var_os("AGENTVFS_AUTHORITY_WORKERS")
        .and_then(|value| value.to_str().and_then(|text| text.parse::<usize>().ok()))
        .filter(|count| (1..=256).contains(count))
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|count| count.get().min(16))
                .unwrap_or(4)
        })
}

/// Accepted-connection cap, configurable for small sandbox control planes.
fn authority_max_connections() -> usize {
    std::env::var_os("AGENTVFS_AUTHORITY_MAX_CONNECTIONS")
        .and_then(|value| value.to_str().and_then(|text| text.parse::<usize>().ok()))
        .filter(|count| (1..=65_536).contains(count))
        .unwrap_or(DEFAULT_MAX_CONNECTIONS)
}

/// Idle Unix-connection lifetime; active requests are never reaped.
fn authority_idle_timeout() -> Duration {
    std::env::var_os("AGENTVFS_AUTHORITY_IDLE_TIMEOUT_MS")
        .and_then(|value| value.to_str().and_then(|text| text.parse::<u64>().ok()))
        .filter(|millis| *millis > 0)
        .map(Duration::from_millis)
        .unwrap_or(CONNECTION_TIMEOUT)
}

/// Whether a request line asks to keep the connection open. Unknown to
/// older authorities (serde ignores the field), and a request without it
/// still gets one request per connection.
fn wants_keepalive(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|value| value.get("keepalive").and_then(|flag| flag.as_bool()))
        .unwrap_or(false)
}

fn write_response(stream: &mut UnixStream, response: &str) {
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.write_all(b"\n");
    let _ = stream.flush();
}

/// Answer an oversized or undecodable line and close: the framing is lost,
/// so the connection cannot be reused.
fn answer_and_close(stream: &UnixStream, code: &str, message: &str) {
    let response = Response::err(code, message);
    if let Ok(mut stream) = stream.try_clone() {
        write_response(
            &mut stream,
            &serde_json::to_string(&response).expect("static error response serializes"),
        );
    }
}

/// Serve forever (foreground). Returns when a client issues `shutdown`: all
/// in-flight requests drain, the socket file is removed, and the caller can
/// exit normally. Startup failures (store open, live authority on the socket)
/// return the error instead.
pub fn serve(config: ServeConfig) -> io::Result<()> {
    let authority = Arc::new(Authority::open(&config.store_root)?);
    let listener = bind_socket(&config.socket_path)?;
    std::fs::set_permissions(&config.socket_path, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    let http = match config.http_listen {
        Some(address) => {
            let token = config
                .remote_token
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    invalid("--listen requires a nonempty AGENTVFS_REMOTE_TOKEN".into())
                })?;
            if !token.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) {
                return Err(invalid(
                    "AGENTVFS_REMOTE_TOKEN must be printable ASCII".into(),
                ));
            }
            let listener = TcpListener::bind(address)?;
            eprintln!(
                "agentvfs-repo: remote HTTP listening on {}",
                listener.local_addr()?
            );
            Some((listener, token))
        }
        None => None,
    };
    let http_handle = http.map(|(listener, token)| {
        let authority = Arc::clone(&authority);
        std::thread::spawn(move || serve_http(listener, authority, token))
    });

    // The workers' completion channel is not pollable, so a finished
    // request pokes this eventfd and the acceptor's poll returns at once.
    // SAFETY: plain syscall; the fd is owned by this function.
    let wake = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    let poll_ms = if wake >= 0 { 100 } else { 1 };
    let (done_tx, done_rx) = std::sync::mpsc::channel::<(usize, bool)>();
    let pool = WorkerPool::new(authority_workers(), Arc::clone(&authority), done_tx, wake);
    let max_connections = authority_max_connections();
    let idle_timeout = authority_idle_timeout();
    let mut connections: std::collections::HashMap<usize, Connection> =
        std::collections::HashMap::new();
    let mut next_id = 0usize;
    let mut serve_error = None;
    loop {
        if authority.should_shutdown() {
            break;
        }
        // Workers that finished: free the connection, or close it when the
        // request did not ask to keep it open.
        while let Ok((id, keepalive)) = done_rx.try_recv() {
            match connections.get_mut(&id) {
                Some(connection) if keepalive => {
                    connection.busy = false;
                    connection.last_activity = Instant::now();
                }
                _ => {
                    connections.remove(&id);
                }
            }
        }
        connections.retain(|_, connection| {
            connection.busy
                || !connection.pending.is_empty()
                || connection.last_activity.elapsed() < idle_timeout
        });
        let mut fds: Vec<libc::pollfd> = Vec::with_capacity(connections.len() + 2);
        let mut slots: Vec<PollSlot> = Vec::with_capacity(connections.len() + 2);
        if wake >= 0 {
            fds.push(libc::pollfd {
                fd: wake,
                events: libc::POLLIN,
                revents: 0,
            });
            slots.push(PollSlot::Wake);
        }
        if connections.len() < max_connections {
            fds.push(libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            slots.push(PollSlot::Listener);
        }
        for (id, connection) in &connections {
            if connection.busy {
                continue;
            }
            fds.push(libc::pollfd {
                fd: connection.stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            slots.push(PollSlot::Conn(*id));
        }
        // SAFETY: every fd in the set is owned by this loop for the call.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, poll_ms) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                serve_error = Some(error);
                break;
            }
            continue;
        }
        for (index, pfd) in fds.iter().enumerate() {
            if pfd.revents == 0 {
                continue;
            }
            let id = match slots[index] {
                PollSlot::Wake => {
                    let mut counter = [0u8; 8];
                    // SAFETY: an 8-byte read into a stack buffer.
                    unsafe { libc::read(wake, counter.as_mut_ptr().cast(), 8) };
                    continue;
                }
                PollSlot::Listener => {
                    loop {
                        if connections.len() >= max_connections {
                            break;
                        }
                        match listener.accept() {
                            Ok((stream, _)) => {
                                let _ = stream.set_read_timeout(Some(CONNECTION_TIMEOUT));
                                let _ = stream.set_write_timeout(Some(CONNECTION_TIMEOUT));
                                connections.insert(
                                    next_id,
                                    Connection {
                                        stream,
                                        pending: Vec::new(),
                                        busy: false,
                                        last_activity: Instant::now(),
                                    },
                                );
                                next_id += 1;
                            }
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                            Err(e) => {
                                serve_error = Some(e);
                                break;
                            }
                        }
                    }
                    continue;
                }
                PollSlot::Conn(id) => id,
            };
            let Some(connection) = connections.get_mut(&id) else {
                continue;
            };
            let mut chunk = [0u8; 8192];
            match (&connection.stream).read(&mut chunk) {
                Ok(0) => {
                    connections.remove(&id);
                    continue;
                }
                Ok(read) => {
                    connection.last_activity = Instant::now();
                    connection.pending.extend_from_slice(&chunk[..read]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    connections.remove(&id);
                    continue;
                }
            }
            let Some(newline) = connection.pending.iter().position(|byte| *byte == b'\n') else {
                if connection.pending.len() > MAX_REQUEST_BYTES {
                    answer_and_close(
                        &connection.stream,
                        "invalid_input",
                        &format!("agentvfs: request exceeds the {MAX_REQUEST_BYTES}-byte limit"),
                    );
                    connections.remove(&id);
                }
                continue;
            };
            let line: Vec<u8> = connection.pending.drain(..=newline).collect();
            let line = &line[..line.len() - 1];
            if line.len() > MAX_REQUEST_BYTES {
                answer_and_close(
                    &connection.stream,
                    "invalid_input",
                    &format!("agentvfs: request exceeds the {MAX_REQUEST_BYTES}-byte limit"),
                );
                connections.remove(&id);
                continue;
            }
            let Ok(line) = std::str::from_utf8(line) else {
                answer_and_close(
                    &connection.stream,
                    "invalid_input",
                    "agentvfs: request line is not valid UTF-8",
                );
                connections.remove(&id);
                continue;
            };
            let Ok(stream) = connection.stream.try_clone() else {
                connections.remove(&id);
                continue;
            };
            let job = Job {
                id,
                line: line.to_string(),
                stream,
                keepalive: wants_keepalive(line),
            };
            if pool.try_execute(job) {
                connection.busy = true;
            } else {
                // The queue is full: put the line back and retry on the next
                // poll rather than blocking the acceptor.
                let mut restore = line.as_bytes().to_vec();
                restore.push(b'\n');
                connection.pending.splice(0..0, restore);
            }
        }
    }
    authority.shutdown.store(true, Ordering::SeqCst);
    pool.shutdown();
    drop(connections);
    if wake >= 0 {
        // SAFETY: the fd was created above and is not used after this.
        unsafe { libc::close(wake) };
    }
    if let Some(handle) = http_handle {
        match handle.join() {
            Ok(Ok(())) => {}
            Ok(Err(error)) if serve_error.is_none() => serve_error = Some(error),
            Ok(Err(_)) => {}
            Err(_) if serve_error.is_none() => {
                serve_error = Some(io::Error::other("remote HTTP thread panicked"));
            }
            Err(_) => {}
        }
    }
    let _ = std::fs::remove_file(&config.socket_path);
    match serve_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::working_tree::{Entry, EntryKind, WorkingTree};

    fn publish(store: &ObjectStore, branch: &str, content: Option<&[u8]>) -> Hash {
        let tree = WorkingTree::new();
        if let Some(content) = content {
            tree.upsert(
                b"/f",
                Entry {
                    kind: EntryKind::Blob,
                    hash: store.write_blob(content).unwrap(),
                    mode: 0o100644,
                    uid: 0,
                    gid: 0,
                    attrs: None,
                },
            );
        }
        let root = crate::tree_serialize::serialize_working_tree_v2(
            &tree,
            store,
            &mut Vec::new(),
            None,
        )
        .unwrap();
        crate::repository::publish_tree_commit(store, branch, root)
            .unwrap()
            .commit
    }

    #[test]
    fn fan_in_continue_releases_the_registry() {
        let tmp = tempfile::tempdir().unwrap();
        let authority = Arc::new(Authority::open(&tmp.path().join("store")).unwrap());
        let store = authority.repo.store();
        let base = publish(store, "main", None);
        store.write_ref("feature", &base).unwrap();
        publish(store, "main", Some(b"ours"));
        publish(store, "feature", Some(b"theirs"));
        let attached: Value = serde_json::from_str(&authority.handle_line(
            r#"{"op":"workspace-attach","workspace":"main-api","branch":"main"}"#,
        ))
        .unwrap();
        assert_eq!(attached["ok"], json!(true));
        let started: Value = serde_json::from_str(&authority.handle_line(
            r#"{"op":"fan-in","workspace":"main-api","operation_id":"op-registry-continue","sources":["feature"],"continue_on_conflict":false}"#,
        ))
        .unwrap();
        assert_eq!(started["result"]["report"]["status"], json!("Conflicted"));

        let key = crate::fan_in::fan_in_operation_key("op-registry-continue").unwrap();
        crate::fan_in::pointer_seam::arm(&key);
        let continuing = {
            let authority = Arc::clone(&authority);
            std::thread::spawn(move || {
                authority.handle_line(
                    r#"{"op":"fan-in-continue","workspace":"main-api","operation_id":"op-registry-continue"}"#,
                )
            })
        };
        crate::fan_in::pointer_seam::wait_parked(&key);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let pinging = {
            let authority = Arc::clone(&authority);
            std::thread::spawn(move || {
                let response = authority.handle_line(r#"{"op":"ping"}"#);
                done_tx.send(response).unwrap();
            })
        };
        let early = done_rx.recv_timeout(Duration::from_millis(250));
        crate::fan_in::pointer_seam::release(&key);
        continuing.join().expect("continue thread");
        pinging.join().expect("ping thread");
        let response: Value = serde_json::from_str(
            &early.expect("ping must not wait for a parked fan-in continue"),
        )
        .unwrap();
        assert_eq!(response["ok"], json!(true));
    }
}
