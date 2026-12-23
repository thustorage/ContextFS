//! Phase 1 synchronous UDS control service for the Rust Sandbox Runtime.
//!
//! This module wires the Phase 0 contract in [`crate::sandbox_runtime`] and
//! the Phase 1 process ownership foundation in
//! [`crate::sandbox_runtime_process`] into one host-level runtime service:
//!
//! - a synchronous [`RuntimeService`] owning the per-sandbox state table,
//!   rebuildable [`ProcessStateStore`] cache, non-blocking [`RuntimeLease`],
//!   deterministic per-sandbox lock ordering, receipt recording/idempotency,
//!   completion state transitions, fork child-slot registration and the
//!   fs_only `NotImplemented` boundaries;
//! - a [`SandboxBackend`] trait that keeps Firecracker/nydusd/memsnap
//!   specifics behind a synchronous backend boundary, with a deterministic
//!   [`MockBackend`] for service/client smoke tests;
//! - a line-oriented Unix-socket server ([`RuntimeServer`]) using a fixed
//!   worker pool, one newline-delimited JSON [`RuntimeRequest`] per
//!   connection, `0600` socket permissions, stale-socket takeover, and an
//!   explicit shutdown flag that drains workers and unlinks the socket.
//!
//! Phase 1 `fs_only` behavior is preserved; Phase 2 adds single-sandbox
//! Firecracker `live_deferred` checkpoint/land/restore/rollback with atomic
//! rebuildable pending persistence, resume-fence and post-fetch dirty-safety
//! semantics; Phase 3 adds fork into pre-created Preparing child sandboxes
//! (family or per-child memsnap serve, layered child stores, per-child
//! failure isolation), per-sandbox warm-pool acceptance, and rebuildable
//! persisted parent-store layer chains across restarts. Phase 5 adds bounded
//! guest dispatch on the same fixed workers, with stop/shutdown cancellation.
//! No async runtime, new database, or per-sandbox supervisor thread is introduced.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::commit::RuntimeCompat;
use crate::hash::{hash_to_hex, object_hash, Hash};
use crate::sandbox_runtime::sandbox_runtime_guest::{
    run_guest, GuestControlPlane, GuestRunOptions,
};
use crate::sandbox_runtime::{
    complete_publish, plan_operation, reconcile_recovery, CaptureMode, CasTruth, CheckpointReceipt,
    CheckpointRef, CheckpointTimings, CheckpointWatermark, ChildForkOutcome, ChildForkResult,
    CleanupContext, CleanupPolicy, DerivedSockets, DirtyMode, FamilyServeIdentity, FetchState,
    ForkChildTimings, ForkReceipt, ForkTimings, LifecycleReceipt, LifecycleTimings, OperationBody,
    OperationContext, OperationId, OperationKind, OperationPlan, PendingArtifactState,
    PendingCapture, PendingCheckpointRecord, PendingManifestShape, PendingRecoveryOutcome,
    PendingState, PublishedCheckpoint, Receipt, RecordedOperation, RecoveryTimings, RestoreReceipt,
    ResumeMode, ResumeToken, RollbackReceipt, RuntimeCacheState, RuntimeConfigV1, RuntimeError,
    RuntimeRequest, RuntimeResponse, SandboxHandle, SandboxState, StatusReceipt,
};
use crate::sandbox_runtime_process::{
    clear_stale_socket, probe_unix_socket, validate_socket_path, ProcessError, ProcessRecord,
    ProcessStateRecord, ProcessStateStore, RuntimeLease, SocketProbe, SEED_SERVE_PROCESS_KEY,
};

/// Largest accepted control request line (bytes, excluding the newline).
pub const MAX_CONTROL_LINE_BYTES: usize = 1 << 20;
/// Per-worker bounded queue depth multiplier.
pub const DEFAULT_WORKER_QUEUE_DEPTH: usize = 4;
/// Upper bound on the fixed worker pool size.
pub const MAX_SERVER_WORKERS: usize = 256;
/// Upper bound on concurrent pending (partial-line) control connections.
pub const MAX_PENDING_CONNECTIONS: usize = 1024;

const SERVICE_STATE_FORMAT_VERSION: u32 = 1;
const FALLBACK_OPERATION_ID: &str = "invalid-request";
const SOCKET_IO_TIMEOUT_MS: u64 = 30_000;
const POLL_TIMEOUT_MS: i32 = 100;
const READ_CHUNK_BYTES: usize = 8192;
const OPERATIONS_DIR_NAME: &str = "ops";
const MAX_OPERATION_RECORD_BYTES: u64 = 4 << 20;

static OPERATION_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Default fixed worker pool size: available parallelism capped at 16.
pub fn default_worker_count() -> usize {
    thread::available_parallelism()
        .map(|count| count.get().min(16))
        .unwrap_or(4)
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ---------------------------------------------------------------------------
// Backend boundary
// ---------------------------------------------------------------------------

/// Per-sandbox paths derived from the typed config and the runtime's
/// rebuildable state directory. Backends use these directly instead of
/// re-deriving socket names or touching global config.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxPaths {
    pub sandbox_dir: PathBuf,
    pub socket_dir: PathBuf,
    pub state_dir: PathBuf,
    pub vhost_socket: PathBuf,
    pub nydusd_api_socket: PathBuf,
    pub firecracker_api_socket: PathBuf,
}

impl SandboxPaths {
    fn from_config(
        slot_state_dir: &Path,
        config: &RuntimeConfigV1,
        sockets: DerivedSockets,
    ) -> Self {
        Self {
            sandbox_dir: config.sandbox_dir.clone(),
            socket_dir: config.socket_dir.clone(),
            state_dir: slot_state_dir.to_path_buf(),
            vhost_socket: sockets.vhost,
            nydusd_api_socket: sockets.nydusd_api,
            firecracker_api_socket: sockets.firecracker_api,
        }
    }
}

/// Immutable request context handed to a [`SandboxBackend`].
pub struct BackendCall<'a> {
    pub op_id: &'a OperationId,
    pub handle: &'a SandboxHandle,
    pub config: &'a RuntimeConfigV1,
    pub paths: &'a SandboxPaths,
    pub last_published: Option<&'a CheckpointRef>,
    pub committed_checkpoints: &'a [CheckpointRef],
    /// Nearest-first read-only parent memory/FS store layers, derived from
    /// `config.parent_store` and extended across nested forks. When empty the
    /// backend falls back to `config.parent_store` alone.
    pub parent_store_layers: &'a [PathBuf],
}

/// One pre-created child sandbox handed to [`SandboxBackend::fork`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForkChildCall {
    pub handle: SandboxHandle,
    pub config: RuntimeConfigV1,
    pub paths: SandboxPaths,
    pub parent_store_layers: Vec<PathBuf>,
}

/// Per-child backend outcome of one fork operation. A failed child is
/// already isolated and reaped by the backend; its `processes` are stopped
/// records and sibling/parent runtimes are untouched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendForkChildOutcome {
    pub handle: SandboxHandle,
    pub outcome: ChildForkOutcome,
    pub load_us: u64,
    pub timings: ForkChildTimings,
    pub processes: Vec<ProcessRecord>,
}

/// Outcome of one fork operation against a committed landed checkpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendForkOutcome {
    pub children: Vec<BackendForkChildOutcome>,
    pub family_serve: Option<FamilyServeIdentity>,
    pub parent_tree: Hash,
    pub manifest_depth: u32,
    pub runtime_compat: RuntimeCompat,
    pub timings_us: u64,
    pub timings: ForkTimings,
    pub parent_processes: Vec<ProcessRecord>,
}

/// Current memory base (landed manifest + depth) of a live-deferred VM. A
/// fresh boot has none (the first checkpoint is the parentless live root);
/// after a live checkpoint or restore it names the manifest future parented
/// Diffs inherit from. In-place rollback leaves it unchanged because guest
/// memory is not rewound.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointMemoryBase {
    pub manifest: Hash,
    pub depth: u32,
}

/// Input context for one live-deferred checkpoint transaction.
pub struct LiveCheckpointCall<'a> {
    pub call: BackendCall<'a>,
    pub memory_base: Option<CheckpointMemoryBase>,
}

/// Outcome of a completed live-deferred checkpoint publication (checkpoint
/// transaction or pending land retry).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendLiveCheckpointOutcome {
    pub commit: Hash,
    pub tree_root: Hash,
    pub manifest: Hash,
    pub manifest_depth: u32,
    pub runtime_compat: RuntimeCompat,
    pub timings: CheckpointTimings,
    pub lineage_advanced: bool,
    pub processes: Vec<ProcessRecord>,
}

/// Outcome of one restore (or rollback mode=restore) transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendRestoreOutcome {
    pub generation: u64,
    pub resume_token: ResumeToken,
    pub timings: RecoveryTimings,
    pub manifest_depth: u32,
    pub processes: Vec<ProcessRecord>,
}

/// Milestone observer for a live-deferred transaction. The service persists
/// each pending snapshot atomically (pending operation/tree/expected-old/
/// artifact/VM-state) and records the outcome of any best-effort resume fence
/// so a pre-fetch failure can return to Running while a post-fetch failure
/// keeps the pending artifact or requires stop/restore.
pub trait LiveTransactionObserver {
    fn pending_updated(&mut self, record: &PendingCheckpointRecord) -> Result<(), RuntimeError>;
    fn pending_cleared(&mut self) -> Result<(), RuntimeError>;
    fn dirty_fetch_updated(&mut self, state: FetchState);
    fn resume_fence(&mut self, resumed: bool);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendCreateOutcome {
    pub processes: Vec<ProcessRecord>,
    pub timings: LifecycleTimings,
}

impl BackendCreateOutcome {
    pub fn empty() -> Self {
        Self {
            processes: Vec::new(),
            timings: LifecycleTimings::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendStartOutcome {
    pub processes: Vec<ProcessRecord>,
    pub timings: LifecycleTimings,
}

impl BackendStartOutcome {
    pub fn empty() -> Self {
        Self {
            processes: Vec::new(),
            timings: LifecycleTimings::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendStatusOutcome {
    pub processes_running: bool,
    pub processes: Vec<ProcessRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendCheckpointOutcome {
    pub commit: Hash,
    pub tree_root: Hash,
    pub timings: CheckpointTimings,
    pub lineage_advanced: bool,
    pub processes: Vec<ProcessRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendRollbackOutcome {
    pub generation: u64,
    pub resume_token: ResumeToken,
    pub timings: RecoveryTimings,
    pub processes: Vec<ProcessRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendStopOutcome {
    pub processes: Vec<ProcessRecord>,
}

impl BackendStopOutcome {
    pub fn empty() -> Self {
        Self {
            processes: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendRecoverOutcome {
    pub cas: CasTruth,
    pub processes: Vec<ProcessRecord>,
    /// Backend-truth classification of the pending capture artifact, when a
    /// pending record existed. Recovery never infers retryability from cached
    /// metadata alone.
    pub pending_artifact: Option<PendingArtifactState>,
    /// Live process adoption restores the service to this state instead of
    /// the generic post-cleanup `Stopped` state.
    pub recovered_state: Option<SandboxState>,
}

/// Synchronous backend boundary for the Firecracker `fs_only` and
/// live-deferred lifecycle, including fork and layered recovery.
///
/// Implementations must be `Send + Sync`: the fixed worker pool may call the
/// backend concurrently for different sandboxes, while every call for one
/// sandbox — including [`SandboxBackend::status`] — is serialized through
/// that sandbox's operation lock (a Fork holds its parent and every child
/// lock in deterministic sorted key order). A concurrent request for a busy
/// sandbox returns `Busy(state)` without entering the backend. Methods
/// receive no `RuntimeService` state handles: process supervision (for
/// example the `ProcessSupervisor`) is owned by the backend and returned as
/// rebuildable [`ProcessRecord`] entries.
pub trait SandboxBackend: Send + Sync {
    fn create(&self, call: &BackendCall<'_>) -> Result<BackendCreateOutcome, RuntimeError>;
    fn start(&self, call: &BackendCall<'_>) -> Result<BackendStartOutcome, RuntimeError>;
    fn status(&self, call: &BackendCall<'_>) -> Result<BackendStatusOutcome, RuntimeError>;
    fn checkpoint(&self, call: &BackendCall<'_>) -> Result<BackendCheckpointOutcome, RuntimeError>;
    fn rollback_inplace(
        &self,
        call: &BackendCall<'_>,
        target: &CheckpointRef,
    ) -> Result<BackendRollbackOutcome, RuntimeError>;
    fn rollback_guest(
        &self,
        call: &BackendCall<'_>,
        target: &CheckpointRef,
        seq: u64,
        resume_step: Option<u64>,
    ) -> Result<BackendRollbackOutcome, RuntimeError> {
        let _ = (seq, resume_step);
        self.rollback_inplace(call, target)
    }
    fn stop(&self, call: &BackendCall<'_>) -> Result<BackendStopOutcome, RuntimeError>;
    fn kill(&self, call: &BackendCall<'_>) -> Result<BackendStopOutcome, RuntimeError>;
    fn recover(
        &self,
        call: &BackendCall<'_>,
        pending: Option<&PendingCheckpointRecord>,
    ) -> Result<BackendRecoverOutcome, RuntimeError>;

    /// Run one live-deferred checkpoint transaction (quiesce → pause +
    /// state-only snapshot → runtime_prepare → dirty/prefault/capture →
    /// resume → land → publish). Milestones are reported through `observer`
    /// so pending state is durable before and across resume.
    fn checkpoint_live(
        &self,
        call: &LiveCheckpointCall<'_>,
        observer: &mut dyn LiveTransactionObserver,
    ) -> Result<BackendLiveCheckpointOutcome, RuntimeError> {
        let _ = (call, observer);
        Err(RuntimeError::NotImplemented {
            feature: "live_deferred checkpoint in this backend".into(),
        })
    }

    /// Resolve a pending captured artifact through land (or explicit force
    /// land) and publication. A manifest already landed in the store is
    /// only re-validated and published.
    fn land_pending(
        &self,
        call: &BackendCall<'_>,
        pending: &PendingCheckpointRecord,
        force: bool,
        observer: &mut dyn LiveTransactionObserver,
    ) -> Result<BackendLiveCheckpointOutcome, RuntimeError> {
        let _ = (call, pending, force, observer);
        Err(RuntimeError::NotImplemented {
            feature: "live_deferred land in this backend".into(),
        })
    }

    /// Restore a committed landed live-deferred checkpoint into a fresh
    /// single-sandbox generation (stop/reap old generation, pin the exact
    /// commit, dual-UFFD serve + snapshot load, resume).
    fn restore(
        &self,
        call: &BackendCall<'_>,
        target: &CheckpointRef,
    ) -> Result<BackendRestoreOutcome, RuntimeError> {
        let _ = (call, target);
        Err(RuntimeError::NotImplemented {
            feature: "restore in this backend".into(),
        })
    }

    /// Fork a committed landed live-deferred checkpoint into pre-created
    /// child sandboxes: validate the layered checkpoint, bind the family
    /// UFFD sockets, load children in bounded parallel with per-child failure
    /// isolation, and keep the parent running. Per-child failures are
    /// reported as `Failed` outcomes; an `Err` means no child was touched and
    /// all backend cleanup already completed.
    fn fork(
        &self,
        call: &BackendCall<'_>,
        parent: &CheckpointRef,
        children: &[ForkChildCall],
    ) -> Result<BackendForkOutcome, RuntimeError> {
        let _ = (call, parent, children);
        Err(RuntimeError::NotImplemented {
            feature: "fork in this backend".into(),
        })
    }

    /// Release backend-owned warm resources (pure FC pool slots, family
    /// serves) when the runtime service shuts down. Sandbox processes are
    /// owned per sandbox and are not torn down here.
    fn shutdown(&self) {}
}

/// Minimal deterministic in-memory backend for `agentvfs-sandbox serve`
/// smoke runs and client/service tests. Real Firecracker/nydusd process
/// ownership is supplied by a separate `SandboxBackend` implementation.
#[derive(Default)]
pub struct MockBackend {
    state: Mutex<MockBackendState>,
}

#[derive(Default)]
struct MockBackendState {
    counters: BTreeMap<(String, u64), u64>,
    checkpoints: BTreeMap<(String, u64), Vec<PublishedCheckpoint>>,
    heads: BTreeMap<(String, u64), Hash>,
}

impl MockBackend {
    pub fn new() -> Self {
        Self::default()
    }

    fn key(call: &BackendCall<'_>) -> (String, u64) {
        (
            call.handle.sandbox_id.as_str().to_string(),
            call.handle.generation,
        )
    }
}

impl SandboxBackend for MockBackend {
    fn create(&self, _call: &BackendCall<'_>) -> Result<BackendCreateOutcome, RuntimeError> {
        Ok(BackendCreateOutcome::empty())
    }

    fn start(&self, _call: &BackendCall<'_>) -> Result<BackendStartOutcome, RuntimeError> {
        Ok(BackendStartOutcome::empty())
    }

    fn status(&self, _call: &BackendCall<'_>) -> Result<BackendStatusOutcome, RuntimeError> {
        Ok(BackendStatusOutcome {
            processes_running: true,
            processes: Vec::new(),
        })
    }

    fn checkpoint(&self, call: &BackendCall<'_>) -> Result<BackendCheckpointOutcome, RuntimeError> {
        let key = Self::key(call);
        let mut state = lock_unpoisoned(&self.state);
        let counter = state.counters.entry(key.clone()).or_insert(0);
        *counter += 1;
        let seed = format!("{}:{}:{}", key.0, key.1, *counter);
        let commit = object_hash(b"mock-commit", seed.as_bytes());
        let tree_root = object_hash(b"mock-tree", seed.as_bytes());
        state
            .checkpoints
            .entry(key.clone())
            .or_default()
            .push(PublishedCheckpoint {
                commit,
                tree: tree_root,
                manifest: None,
                manifest_depth: None,
                runtime_snapshot_ref: None,
                runtime_compat: None,
            });
        state.heads.insert(key, commit);
        Ok(BackendCheckpointOutcome {
            commit,
            tree_root,
            timings: CheckpointTimings::default(),
            lineage_advanced: true,
            processes: Vec::new(),
        })
    }

    fn rollback_inplace(
        &self,
        call: &BackendCall<'_>,
        target: &CheckpointRef,
    ) -> Result<BackendRollbackOutcome, RuntimeError> {
        let key = Self::key(call);
        let mut state = lock_unpoisoned(&self.state);
        state.heads.insert(key, target.commit);
        let resume_token = ResumeToken::new(format!("resume-{}", call.op_id)).map_err(|error| {
            RuntimeError::InvalidRequest {
                reason: error.to_string(),
            }
        })?;
        Ok(BackendRollbackOutcome {
            generation: call.handle.generation,
            resume_token,
            timings: RecoveryTimings::default(),
            processes: Vec::new(),
        })
    }

    fn stop(&self, _call: &BackendCall<'_>) -> Result<BackendStopOutcome, RuntimeError> {
        Ok(BackendStopOutcome::empty())
    }

    fn kill(&self, _call: &BackendCall<'_>) -> Result<BackendStopOutcome, RuntimeError> {
        Ok(BackendStopOutcome::empty())
    }

    fn checkpoint_live(
        &self,
        call: &LiveCheckpointCall<'_>,
        observer: &mut dyn LiveTransactionObserver,
    ) -> Result<BackendLiveCheckpointOutcome, RuntimeError> {
        let bc = &call.call;
        let key = Self::key(bc);
        let mut state = lock_unpoisoned(&self.state);
        let counter = state.counters.entry(key.clone()).or_insert(0);
        *counter += 1;
        let seed = format!("mock-live:{}:{}:{}", key.0, key.1, *counter);
        let manifest = object_hash(b"mock-live-manifest", seed.as_bytes());
        let tree = object_hash(b"mock-live-tree", seed.as_bytes());
        let tail = object_hash(b"mock-live-tail", seed.as_bytes());
        let mem_size = bc
            .config
            .firecracker
            .as_ref()
            .map(|fc| fc.mem_size_mib * 1024 * 1024)
            .unwrap_or(4096);
        let expected_old = Some(object_hash(b"mock-live-old", seed.as_bytes()));
        let (depth, shape, dirty_parent) = match call.memory_base {
            Some(base) => (
                base.depth + 1,
                PendingManifestShape::DiffSparse {
                    parent: base.manifest,
                },
                Some(base.manifest),
            ),
            None => (0, PendingManifestShape::RootDense, None),
        };
        let dirty_fetch = if bc.config.mem.dirty == Some(DirtyMode::Union) {
            FetchState::Issued
        } else {
            FetchState::NotIssued
        };
        let make = |state: PendingState, vm_paused: bool, capture_retained: bool| {
            PendingCheckpointRecord {
                operation_id: bc.op_id.clone(),
                is_root: call.memory_base.is_none(),
                tree,
                expected_old,
                manifest,
                manifest_depth: depth,
                shape: shape.clone(),
                mem_size,
                tail_hash: tail,
                vmstate: bc
                    .config
                    .sandbox_dir
                    .join(format!("mock-vmstate-{}.bin", hash_to_hex(&manifest))),
                store: bc.config.store.clone(),
                dirty_parent,
                dirty_fetch,
                state,
                vm_paused,
                resumed_at_ns: if vm_paused { None } else { Some(1) },
                blocked_subsequent_boundaries: false,
                capture_retained,
                quiesce: None,
                vm_resumed: !vm_paused,
                guest_released: !vm_paused,
                detail: None,
            }
        };
        observer.dirty_fetch_updated(dirty_fetch);
        observer.pending_updated(&make(PendingState::Captured, true, true))?;
        observer.pending_updated(&make(PendingState::Captured, false, true))?;
        observer.pending_updated(&make(PendingState::Landed, false, false))?;
        let compat = RuntimeCompat::new(
            "firecracker",
            "mock",
            mem_size,
            1,
            "{\"arch\":\"x86_64\",\"config\":{\"mem_size_mib\":512,\"vcpu_count\":1}}",
        );
        let commit = object_hash(b"mock-live-commit", seed.as_bytes());
        state
            .checkpoints
            .entry(key.clone())
            .or_default()
            .push(PublishedCheckpoint {
                commit,
                tree,
                manifest: Some(manifest),
                manifest_depth: Some(depth),
                runtime_snapshot_ref: Some(manifest),
                runtime_compat: Some(compat.clone()),
            });
        state.heads.insert(key, commit);
        Ok(BackendLiveCheckpointOutcome {
            commit,
            tree_root: tree,
            manifest,
            manifest_depth: depth,
            runtime_compat: compat,
            timings: CheckpointTimings::default(),
            lineage_advanced: true,
            processes: Vec::new(),
        })
    }

    fn land_pending(
        &self,
        call: &BackendCall<'_>,
        pending: &PendingCheckpointRecord,
        _force: bool,
        observer: &mut dyn LiveTransactionObserver,
    ) -> Result<BackendLiveCheckpointOutcome, RuntimeError> {
        let mut record = pending.clone();
        record.state = PendingState::Landed;
        record.capture_retained = false;
        observer.pending_updated(&record)?;
        let key = Self::key(call);
        let mem_size = pending.mem_size;
        let compat = RuntimeCompat::new(
            "firecracker",
            "mock",
            mem_size,
            1,
            "{\"arch\":\"x86_64\",\"config\":{\"mem_size_mib\":512,\"vcpu_count\":1}}",
        );
        let seed = format!(
            "mock-land:{}:{}",
            call.op_id,
            hash_to_hex(&pending.manifest)
        );
        let commit = object_hash(b"mock-live-commit", seed.as_bytes());
        let mut state = lock_unpoisoned(&self.state);
        state
            .checkpoints
            .entry(key.clone())
            .or_default()
            .push(PublishedCheckpoint {
                commit,
                tree: pending.tree,
                manifest: Some(pending.manifest),
                manifest_depth: Some(pending.manifest_depth),
                runtime_snapshot_ref: Some(pending.manifest),
                runtime_compat: Some(compat.clone()),
            });
        state.heads.insert(key, commit);
        Ok(BackendLiveCheckpointOutcome {
            commit,
            tree_root: pending.tree,
            manifest: pending.manifest,
            manifest_depth: pending.manifest_depth,
            runtime_compat: compat,
            timings: CheckpointTimings::default(),
            lineage_advanced: true,
            processes: Vec::new(),
        })
    }

    fn restore(
        &self,
        call: &BackendCall<'_>,
        target: &CheckpointRef,
    ) -> Result<BackendRestoreOutcome, RuntimeError> {
        let key = Self::key(call);
        let state = lock_unpoisoned(&self.state);
        let depth = state
            .checkpoints
            .get(&key)
            .and_then(|list| {
                list.iter()
                    .find(|checkpoint| checkpoint.commit == target.commit)
                    .and_then(|checkpoint| checkpoint.manifest_depth)
            })
            .unwrap_or(0);
        let resume_token = ResumeToken::new(format!("resume-{}", call.op_id)).map_err(|error| {
            RuntimeError::InvalidRequest {
                reason: error.to_string(),
            }
        })?;
        Ok(BackendRestoreOutcome {
            generation: call.handle.generation,
            resume_token,
            timings: RecoveryTimings::default(),
            manifest_depth: depth,
            processes: Vec::new(),
        })
    }

    fn recover(
        &self,
        call: &BackendCall<'_>,
        pending: Option<&PendingCheckpointRecord>,
    ) -> Result<BackendRecoverOutcome, RuntimeError> {
        let key = Self::key(call);
        let state = lock_unpoisoned(&self.state);
        let pending_artifact = pending.map(|record| match record.state {
            PendingState::Lost | PendingState::Invalidated => PendingArtifactState::Lost,
            _ => PendingArtifactState::MissingArtifact,
        });
        Ok(BackendRecoverOutcome {
            cas: CasTruth {
                branch: call.config.branch.clone(),
                head: state.heads.get(&key).copied(),
                published: state.checkpoints.get(&key).cloned().unwrap_or_default(),
                durable_manifests: Vec::new(),
            },
            processes: Vec::new(),
            pending_artifact,
            recovered_state: None,
        })
    }
}

// ---------------------------------------------------------------------------
// Synchronous runtime service
// ---------------------------------------------------------------------------

pub struct RuntimeServiceConfig {
    pub state_dir: PathBuf,
    pub backend: Arc<dyn SandboxBackend>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PersistedSandbox {
    format: u32,
    handle: SandboxHandle,
    state: SandboxState,
    config: RuntimeConfigV1,
    last_published: Option<CheckpointRef>,
    cached_head: Option<Hash>,
    cached_receipt: Option<CheckpointReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending: Option<PendingCheckpointRecord>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    boundaries_blocked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memory_base: Option<CheckpointMemoryBase>,
    /// Rebuildable nearest-first layered parent store chain (persisted so
    /// nested fork children keep their full layer chain across restarts).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    parent_store_layers: Vec<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PersistedOperations {
    format: u32,
    op_id: String,
    records: Vec<RecordedOperation>,
}

#[derive(Clone)]
struct SandboxInner {
    state: SandboxState,
    config: Option<RuntimeConfigV1>,
    capture_mode: CaptureMode,
    last_published: Option<CheckpointRef>,
    committed_checkpoints: Vec<CheckpointRef>,
    cached_head: Option<Hash>,
    cached_checkpoints: Vec<PublishedCheckpoint>,
    cached_receipt: Option<CheckpointReceipt>,
    processes: Vec<ProcessRecord>,
    pending: Option<PendingCheckpointRecord>,
    boundaries_blocked: bool,
    memory_base: Option<CheckpointMemoryBase>,
    parent_store_layers: Vec<PathBuf>,
}

impl SandboxInner {
    fn new() -> Self {
        Self {
            state: SandboxState::Created,
            config: None,
            capture_mode: CaptureMode::FsOnly,
            last_published: None,
            committed_checkpoints: Vec::new(),
            cached_head: None,
            cached_checkpoints: Vec::new(),
            cached_receipt: None,
            processes: Vec::new(),
            pending: None,
            boundaries_blocked: false,
            memory_base: None,
            parent_store_layers: Vec::new(),
        }
    }

    fn pending_capture(&self) -> Option<PendingCapture> {
        self.pending
            .as_ref()
            .map(PendingCheckpointRecord::to_pending_capture)
    }
}

fn same_persisted_slot(before: &SandboxInner, next: &SandboxInner) -> bool {
    before.state == next.state
        && before.config == next.config
        && before.last_published == next.last_published
        && before.cached_head == next.cached_head
        && before.cached_receipt == next.cached_receipt
        && before.processes == next.processes
        && before.pending == next.pending
        && before.boundaries_blocked == next.boundaries_blocked
        && before.memory_base == next.memory_base
        && before.parent_store_layers == next.parent_store_layers
}

struct SandboxSlot {
    handle: SandboxHandle,
    slot_dir: PathBuf,
    store: ProcessStateStore,
    op_lock: Mutex<()>,
    inner: Mutex<SandboxInner>,
}

impl SandboxSlot {
    fn new(handle: SandboxHandle, slot_dir: PathBuf) -> Self {
        let store = ProcessStateStore::in_dir(&slot_dir);
        Self {
            handle,
            slot_dir,
            store,
            op_lock: Mutex::new(()),
            inner: Mutex::new(SandboxInner::new()),
        }
    }
}

type SandboxKey = (String, u64);

fn slot_dir_for(state_dir: &Path, handle: &SandboxHandle) -> PathBuf {
    let digest = blake3::hash(handle.sandbox_id.as_str().as_bytes()).to_hex();
    let hex = digest.as_str();
    state_dir.join(format!("sb-{}-{}", &hex[..24], handle.generation))
}

fn classify_restart_state(state: SandboxState) -> SandboxState {
    match state {
        SandboxState::Created | SandboxState::Failed | SandboxState::Stopped => state,
        _ => SandboxState::Failed,
    }
}

fn status_requires_healthy_processes(state: SandboxState) -> bool {
    matches!(
        state,
        SandboxState::Preparing
            | SandboxState::Running
            | SandboxState::Checkpointing
            | SandboxState::CapturedPending
            | SandboxState::CapturedLanded
            | SandboxState::Restoring
            | SandboxState::Forking
    )
}

fn effective_parent_store_layers(config: &RuntimeConfigV1, stored: &[PathBuf]) -> Vec<PathBuf> {
    if stored.is_empty() {
        config.parent_store.clone().into_iter().collect()
    } else {
        stored.to_vec()
    }
}

/// Service-side validation of a pre-created fork child's typed config.
/// Backend-side validation additionally rechecks CAS truth and runtime shape.
fn validate_fork_child_config(
    parent_config: &RuntimeConfigV1,
    parent_layers: &[PathBuf],
    child_config: &RuntimeConfigV1,
    child_paths: &SandboxPaths,
    seen_sandbox_dirs: &mut BTreeSet<PathBuf>,
    seen_socket_dirs: &mut BTreeSet<PathBuf>,
    seen_stores: &mut BTreeSet<PathBuf>,
) -> Result<Vec<PathBuf>, RuntimeError> {
    let invalid = |reason: String| RuntimeError::InvalidRequest { reason };
    if child_config.mem.capture != CaptureMode::LiveDeferred {
        return Err(invalid("fork child requires capture=live_deferred".into()));
    }
    if child_config.firecracker.is_none() {
        return Err(invalid("fork child requires firecracker settings".into()));
    }
    if child_config.branch != parent_config.branch {
        return Err(invalid(format!(
            "fork child branch {:?} must equal parent branch {:?}",
            child_config.branch, parent_config.branch
        )));
    }
    if child_config.parent_store.as_deref() != Some(parent_config.store.as_path()) {
        return Err(invalid(format!(
            "fork child parent_store {:?} must equal parent store {}",
            child_config.parent_store,
            parent_config.store.display()
        )));
    }
    if child_config.store == parent_config.store || parent_layers.contains(&child_config.store) {
        return Err(invalid(format!(
            "fork child store {} must be a distinct child-local store, not the parent store or parent layer",
            child_config.store.display()
        )));
    }
    if child_config.sandbox_dir == parent_config.sandbox_dir
        || child_config.socket_dir == parent_config.socket_dir
        || child_config.sandbox_dir == parent_config.socket_dir
        || child_config.socket_dir == parent_config.sandbox_dir
    {
        return Err(invalid(format!(
            "fork child dirs (sandbox {}, socket {}) must be distinct from the parent dirs",
            child_config.sandbox_dir.display(),
            child_config.socket_dir.display()
        )));
    }
    if !seen_sandbox_dirs.insert(child_config.sandbox_dir.clone()) {
        return Err(invalid(format!(
            "fork child sandbox_dir {} is reused by another sandbox in this fork",
            child_config.sandbox_dir.display()
        )));
    }
    if !seen_socket_dirs.insert(child_config.socket_dir.clone()) {
        return Err(invalid(format!(
            "fork child socket_dir {} is reused by another sandbox in this fork",
            child_config.socket_dir.display()
        )));
    }
    if !seen_stores.insert(child_config.store.clone()) {
        return Err(invalid(format!(
            "fork child store {} is reused by another sandbox in this fork",
            child_config.store.display()
        )));
    }
    if child_paths.sandbox_dir != child_config.sandbox_dir
        || child_paths.socket_dir != child_config.socket_dir
    {
        return Err(invalid(
            "fork child paths do not match its typed configuration".into(),
        ));
    }
    if child_config.agentvfs.dax_window_mib != parent_config.agentvfs.dax_window_mib {
        return Err(invalid(format!(
            "fork child agentvfs.dax_window_mib {:?} must equal parent {:?} (restored guest holds S_DAX state)",
            child_config.agentvfs.dax_window_mib, parent_config.agentvfs.dax_window_mib
        )));
    }
    if child_config.nydusd.request_queues != parent_config.nydusd.request_queues {
        return Err(invalid(format!(
            "fork child nydusd.request_queues {} must equal parent {}",
            child_config.nydusd.request_queues, parent_config.nydusd.request_queues
        )));
    }
    let mut chain = vec![parent_config.store.clone()];
    chain.extend(parent_layers.iter().cloned());
    Ok(chain)
}

fn persist_slot(slot: &SandboxSlot, inner: &SandboxInner) -> Result<(), ProcessError> {
    let Some(config) = &inner.config else {
        return Ok(());
    };
    let state_path = slot.store.path().display().to_string();
    let persisted = PersistedSandbox {
        format: SERVICE_STATE_FORMAT_VERSION,
        handle: slot.handle.clone(),
        state: inner.state,
        config: config.clone(),
        last_published: inner.last_published.clone(),
        cached_head: inner.cached_head,
        cached_receipt: inner.cached_receipt.clone(),
        pending: inner.pending.clone(),
        boundaries_blocked: inner.boundaries_blocked,
        memory_base: inner.memory_base,
        parent_store_layers: inner.parent_store_layers.clone(),
    };
    let cache = serde_json::to_value(&persisted).map_err(|error| ProcessError::StateIo {
        path: state_path.clone(),
        reason: format!("serialize sandbox cache: {error}"),
    })?;
    let mut record = ProcessStateRecord::new(slot.handle.sandbox_id.as_str())
        .with_generation(slot.handle.generation);
    if let Ok(sockets) = config.derived_sockets() {
        record = record.with_socket(sockets.firecracker_api);
    }
    for process in &inner.processes {
        if process.key != SEED_SERVE_PROCESS_KEY {
            record.push_process(process.clone());
        }
    }
    let _guard = slot.store.lock()?;
    if let Some(persisted) = slot.store.read()? {
        for process in persisted.processes {
            if process.key == SEED_SERVE_PROCESS_KEY
                && !record
                    .processes
                    .iter()
                    .any(|existing| existing.key == process.key)
            {
                record.push_process(process);
            }
        }
    }
    let record = record.with_cache(cache);
    let state_file = slot.store.path().to_path_buf();
    let backup = capture_file_backup(&state_file)?;
    match slot.store.write_locked(&record) {
        Ok(()) => Ok(()),
        Err(error) => {
            restore_file_backup(&backup);
            Err(error)
        }
    }
}

fn operation_record_path(slot: &SandboxSlot, op_id: &OperationId) -> PathBuf {
    let digest = blake3::hash(op_id.as_str().as_bytes()).to_hex();
    slot.slot_dir
        .join(OPERATIONS_DIR_NAME)
        .join(format!("op-{}.json", digest.as_str()))
}

fn write_temp_and_rename(path: &Path, bytes: &[u8]) -> Result<(), ProcessError> {
    let path_display = path.display().to_string();
    let dir = path.parent().ok_or_else(|| ProcessError::StateIo {
        path: path_display.clone(),
        reason: "state path has no parent directory".into(),
    })?;
    fs::create_dir_all(dir).map_err(|error| ProcessError::StateIo {
        path: path_display.clone(),
        reason: format!("create parent: {error}"),
    })?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("state");
    let counter = OPERATION_TMP_COUNTER.fetch_add(1, Ordering::SeqCst);
    let tmp = dir.join(format!(
        ".{file_name}.tmp.{}.{}",
        std::process::id(),
        counter
    ));
    let result = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&tmp);
        return Err(ProcessError::StateIo {
            path: path_display,
            reason: error.to_string(),
        });
    }
    Ok(())
}

fn write_atomic_file(path: &Path, bytes: &[u8]) -> Result<(), ProcessError> {
    write_temp_and_rename(path, bytes)?;
    let Some(dir) = path.parent() else {
        return Ok(());
    };
    if let Err(error) = File::open(dir).and_then(|dir| dir.sync_all()) {
        let _ = fs::remove_file(path);
        return Err(ProcessError::StateIo {
            path: path.display().to_string(),
            reason: format!("fsync directory after rename: {error}"),
        });
    }
    Ok(())
}

/// Restore a previously captured file body. Unlike a fresh commit, a
/// post-rename directory fsync failure is not allowed to discard the
/// restored content; it is best effort.
fn write_atomic_file_restore(path: &Path, bytes: &[u8]) -> Result<(), ProcessError> {
    write_temp_and_rename(path, bytes)?;
    if let Some(dir) = path.parent() {
        let _ = File::open(dir).and_then(|dir| dir.sync_all());
    }
    Ok(())
}

struct FileBackup {
    path: PathBuf,
    previous: Option<Vec<u8>>,
}

fn capture_file_backup(path: &Path) -> Result<FileBackup, ProcessError> {
    let previous = match fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(ProcessError::StateIo {
                path: path.display().to_string(),
                reason: format!("read previous file: {error}"),
            })
        }
    };
    Ok(FileBackup {
        path: path.to_path_buf(),
        previous,
    })
}

fn restore_file_backup(backup: &FileBackup) {
    match &backup.previous {
        Some(bytes) => {
            let _ = write_atomic_file_restore(&backup.path, bytes);
        }
        None => {
            let _ = fs::remove_file(&backup.path);
        }
    }
}

fn load_operation_records(
    slot: &SandboxSlot,
    op_id: &OperationId,
) -> Result<Vec<RecordedOperation>, ProcessError> {
    let path = operation_record_path(slot, op_id);
    let path_display = path.display().to_string();
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(ProcessError::StateIo {
                path: path_display,
                reason: error.to_string(),
            })
        }
    };
    let metadata = file.metadata().map_err(|error| ProcessError::StateIo {
        path: path_display.clone(),
        reason: error.to_string(),
    })?;
    if metadata.len() > MAX_OPERATION_RECORD_BYTES {
        return Err(ProcessError::StateCorrupt {
            path: path_display,
            reason: format!(
                "operation record is {} bytes, over the {MAX_OPERATION_RECORD_BYTES}-byte cap",
                metadata.len()
            ),
        });
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_OPERATION_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| ProcessError::StateIo {
            path: path_display.clone(),
            reason: error.to_string(),
        })?;
    if bytes.len() as u64 > MAX_OPERATION_RECORD_BYTES {
        return Err(ProcessError::StateCorrupt {
            path: path_display,
            reason: format!("operation record exceeds {MAX_OPERATION_RECORD_BYTES} bytes"),
        });
    }
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|error| ProcessError::StateCorrupt {
            path: path_display.clone(),
            reason: format!("malformed operation record JSON: {error}"),
        })?;
    let persisted: PersistedOperations =
        serde_json::from_value(value).map_err(|error| ProcessError::StateCorrupt {
            path: path_display.clone(),
            reason: format!("invalid operation record shape: {error}"),
        })?;
    if persisted.format != SERVICE_STATE_FORMAT_VERSION {
        return Err(ProcessError::StateCorrupt {
            path: path_display,
            reason: format!("unsupported operation record format {}", persisted.format),
        });
    }
    if persisted.op_id != op_id.as_str() {
        return Err(ProcessError::StateCorrupt {
            path: path_display,
            reason: "operation record op_id does not match its key".into(),
        });
    }
    if persisted
        .records
        .iter()
        .any(|record| record.request.op_id != *op_id)
    {
        return Err(ProcessError::StateCorrupt {
            path: path_display,
            reason: "operation record contains a mismatched operation id".into(),
        });
    }
    Ok(persisted.records)
}

fn write_operation_record(
    slot: &SandboxSlot,
    op_id: &OperationId,
    records: &[RecordedOperation],
) -> Result<(), ProcessError> {
    let path = operation_record_path(slot, op_id);
    let path_display = path.display().to_string();
    let persisted = PersistedOperations {
        format: SERVICE_STATE_FORMAT_VERSION,
        op_id: op_id.as_str().to_string(),
        records: records.to_vec(),
    };
    let mut bytes = serde_json::to_vec(&persisted).map_err(|error| ProcessError::StateIo {
        path: path_display.clone(),
        reason: format!("serialize operation records: {error}"),
    })?;
    bytes.push(b'\n');
    if bytes.len() as u64 > MAX_OPERATION_RECORD_BYTES {
        return Err(ProcessError::StateIo {
            path: path_display,
            reason: format!(
                "operation record is {} bytes, over the {MAX_OPERATION_RECORD_BYTES}-byte cap",
                bytes.len()
            ),
        });
    }
    write_atomic_file(&path, &bytes)
}

fn mark_failed(slot: &SandboxSlot) {
    let mut inner = lock_unpoisoned(&slot.inner);
    if let Ok(Some(record)) = slot.store.read() {
        inner.processes = record.processes;
    }
    inner.state = SandboxState::Failed;
    let _ = persist_slot(slot, &inner);
}

fn mark_create_failed(slot: &SandboxSlot) {
    let spawned = slot
        .store
        .read()
        .ok()
        .flatten()
        .map(|record| record.processes);
    let mut inner = lock_unpoisoned(&slot.inner);
    if let Some(spawned) = spawned {
        inner.processes = spawned;
    }
    inner.state = SandboxState::Failed;
    let _ = persist_slot(slot, &inner);
}

fn rollback_inner(slot: &SandboxSlot, before: &SandboxInner) {
    let mut inner = lock_unpoisoned(&slot.inner);
    *inner = before.clone();
    let _ = persist_slot(slot, &inner);
}

fn preserve_failed_after_backend(slot: &SandboxSlot, next: &SandboxInner) {
    let mut failed = next.clone();
    failed.state = SandboxState::Failed;
    let _ = persist_slot(slot, &failed);
    let mut inner = lock_unpoisoned(&slot.inner);
    *inner = failed;
}

fn commit_operation_with_policy(
    slot: &SandboxSlot,
    before: &SandboxInner,
    next: SandboxInner,
    op_id: &OperationId,
    existing_records: &[RecordedOperation],
    record: RecordedOperation,
    keep_failed_after_backend: bool,
) -> Result<(), RuntimeError> {
    let op_path = operation_record_path(slot, op_id);
    let op_backup = match capture_file_backup(&op_path) {
        Ok(backup) => backup,
        Err(error) => {
            if keep_failed_after_backend {
                preserve_failed_after_backend(slot, &next);
            } else {
                rollback_inner(slot, before);
            }
            return Err(RuntimeError::from(error));
        }
    };
    let mut records = existing_records.to_vec();
    records.push(record);
    if let Err(error) = write_operation_record(slot, op_id, &records) {
        restore_file_backup(&op_backup);
        if keep_failed_after_backend {
            preserve_failed_after_backend(slot, &next);
        } else {
            rollback_inner(slot, before);
        }
        return Err(RuntimeError::from(error));
    }
    if !same_persisted_slot(before, &next) {
        if let Err(error) = persist_slot(slot, &next) {
            restore_file_backup(&op_backup);
            if keep_failed_after_backend {
                preserve_failed_after_backend(slot, &next);
            } else {
                rollback_inner(slot, before);
            }
            return Err(RuntimeError::from(error));
        }
    }
    let mut inner = lock_unpoisoned(&slot.inner);
    *inner = next;
    Ok(())
}

fn commit_operation(
    slot: &SandboxSlot,
    before: &SandboxInner,
    next: SandboxInner,
    op_id: &OperationId,
    existing_records: &[RecordedOperation],
    record: RecordedOperation,
) -> Result<(), RuntimeError> {
    commit_operation_with_policy(slot, before, next, op_id, existing_records, record, false)
}

fn commit_rebuildable_operation(
    slot: &SandboxSlot,
    before: &SandboxInner,
    next: SandboxInner,
    op_id: &OperationId,
    existing_records: &[RecordedOperation],
    record: RecordedOperation,
) -> Result<(), RuntimeError> {
    let op_path = operation_record_path(slot, op_id);
    let op_backup = match capture_file_backup(&op_path) {
        Ok(backup) => backup,
        Err(error) => {
            rollback_inner(slot, before);
            return Err(RuntimeError::from(error));
        }
    };
    let mut records = existing_records.to_vec();
    records.push(record);
    if let Err(error) = write_operation_record(slot, op_id, &records) {
        restore_file_backup(&op_backup);
        rollback_inner(slot, before);
        return Err(RuntimeError::from(error));
    }
    let mut inner = lock_unpoisoned(&slot.inner);
    *inner = next;
    Ok(())
}

fn preserve_post_effect_fence(slot: &SandboxSlot, fence: &SandboxInner) {
    {
        let mut inner = lock_unpoisoned(&slot.inner);
        *inner = fence.clone();
    }
    let _ = persist_slot(slot, fence);
}

/// Commit the operation record and state after an irreversible backend
/// effect (live publication or a restored VM generation). On persistence
/// failure the operation record is rolled back, but the service must never
/// restore the pre-operation continuation state: install the caller's
/// Failed fence in memory and best-effort persist it so subsequent
/// checkpoints are blocked until Recover/Stop/Restore reconciles CAS truth.
fn commit_post_effect_operation(
    slot: &SandboxSlot,
    next: SandboxInner,
    fence: SandboxInner,
    op_id: &OperationId,
    existing_records: &[RecordedOperation],
    record: RecordedOperation,
) -> Result<(), RuntimeError> {
    let op_path = operation_record_path(slot, op_id);
    let op_backup = match capture_file_backup(&op_path) {
        Ok(backup) => backup,
        Err(error) => {
            preserve_post_effect_fence(slot, &fence);
            return Err(RuntimeError::from(error));
        }
    };
    let mut records = existing_records.to_vec();
    records.push(record);
    if let Err(error) = write_operation_record(slot, op_id, &records) {
        restore_file_backup(&op_backup);
        preserve_post_effect_fence(slot, &fence);
        return Err(RuntimeError::from(error));
    }
    if let Err(error) = persist_slot(slot, &next) {
        restore_file_backup(&op_backup);
        preserve_post_effect_fence(slot, &fence);
        return Err(RuntimeError::from(error));
    }
    let mut inner = lock_unpoisoned(&slot.inner);
    *inner = next;
    Ok(())
}

fn commit_lifecycle_operation(
    slot: &SandboxSlot,
    before: &SandboxInner,
    next: SandboxInner,
    op_id: &OperationId,
    existing_records: &[RecordedOperation],
    record: RecordedOperation,
) -> Result<(), RuntimeError> {
    commit_operation_with_policy(slot, before, next, op_id, existing_records, record, true)
}

/// One host-level synchronous runtime service. All mutable per-sandbox
/// state is guarded by a per-sandbox operation lock; the sandbox table lock
/// is only held to find/insert slots and never across backend I/O.
pub struct RuntimeService {
    state_dir: PathBuf,
    backend: Arc<dyn SandboxBackend>,
    lease: RuntimeLease,
    sandboxes: Mutex<BTreeMap<SandboxKey, Arc<SandboxSlot>>>,
    guest_runs: Mutex<BTreeMap<SandboxKey, Arc<AtomicBool>>>,
    guest_finished: Mutex<BTreeSet<SandboxKey>>,
}

impl Drop for RuntimeService {
    fn drop(&mut self) {
        self.backend.shutdown();
    }
}

struct GuestRunGuard<'a> {
    active: &'a Mutex<BTreeMap<SandboxKey, Arc<AtomicBool>>>,
    key: SandboxKey,
}

impl Drop for GuestRunGuard<'_> {
    fn drop(&mut self) {
        lock_unpoisoned(self.active).remove(&self.key);
    }
}

impl GuestControlPlane for RuntimeService {
    fn guest_invoke(&self, request: RuntimeRequest) -> Result<Receipt, RuntimeError> {
        self.process_request(&request)
    }
}

impl RuntimeService {
    /// Acquire the non-blocking runtime lease and load rebuildable sandbox
    /// caches from `state_dir`. Corrupt cache entries are ignored (empty
    /// cache) instead of failing serve; active non-terminal states left by a
    /// crashed runtime are classified `Failed` so they can be recovered.
    pub fn open(config: RuntimeServiceConfig) -> Result<Self, ProcessError> {
        let state_dir = config.state_dir;
        if state_dir.as_os_str().is_empty() {
            return Err(ProcessError::StateIo {
                path: state_dir.display().to_string(),
                reason: "state_dir must not be empty".into(),
            });
        }
        let existed = state_dir.exists();
        fs::create_dir_all(&state_dir).map_err(|error| ProcessError::StateIo {
            path: state_dir.display().to_string(),
            reason: format!("create state_dir: {error}"),
        })?;
        if !existed {
            let _ = fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700));
        }
        let lease = RuntimeLease::acquire_in_dir(
            &state_dir,
            format!("agentvfs-sandbox:{}", std::process::id()),
        )?;
        let mut sandboxes: BTreeMap<SandboxKey, Arc<SandboxSlot>> = BTreeMap::new();
        let entries = fs::read_dir(&state_dir).map_err(|error| ProcessError::StateIo {
            path: state_dir.display().to_string(),
            reason: format!("read state_dir: {error}"),
        })?;
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => continue,
            };
            let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
            if !is_dir {
                continue;
            }
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if !name.starts_with("sb-") {
                continue;
            }
            let store = ProcessStateStore::in_dir(&path);
            let Ok(Some(record)) = store.read() else {
                continue;
            };
            let Some(cache) = record.cache.clone() else {
                continue;
            };
            let Ok(persisted) = serde_json::from_value::<PersistedSandbox>(cache) else {
                continue;
            };
            if persisted.format != SERVICE_STATE_FORMAT_VERSION {
                continue;
            }
            if persisted.handle.sandbox_id.as_str() != record.sandbox_id {
                continue;
            }
            if record.generation != Some(persisted.handle.generation) {
                continue;
            }
            if persisted.config.validate().is_err() {
                continue;
            }
            if let Some(pending) = &persisted.pending {
                if pending.validate().is_err() {
                    continue;
                }
            }
            let original_state = persisted.state;
            let classified = classify_restart_state(original_state);
            let capture_mode = persisted.config.mem.capture;
            let mut parent_store_layers = persisted.parent_store_layers.clone();
            if parent_store_layers.is_empty() {
                if let Some(parent) = &persisted.config.parent_store {
                    parent_store_layers.push(parent.clone());
                }
            }
            let key = (
                persisted.handle.sandbox_id.as_str().to_string(),
                persisted.handle.generation,
            );
            let slot = Arc::new(SandboxSlot {
                handle: persisted.handle,
                slot_dir: path,
                store,
                op_lock: Mutex::new(()),
                inner: Mutex::new(SandboxInner {
                    state: classified,
                    config: Some(persisted.config),
                    capture_mode,
                    last_published: persisted.last_published,
                    committed_checkpoints: Vec::new(),
                    cached_head: persisted.cached_head,
                    cached_checkpoints: Vec::new(),
                    cached_receipt: persisted.cached_receipt,
                    processes: record.processes,
                    pending: persisted.pending,
                    boundaries_blocked: persisted.boundaries_blocked,
                    memory_base: persisted.memory_base,
                    parent_store_layers,
                }),
            });
            if classified != original_state {
                let inner = lock_unpoisoned(&slot.inner);
                let _ = persist_slot(&slot, &inner);
            }
            sandboxes.insert(key, slot);
        }
        Ok(Self {
            state_dir,
            backend: config.backend,
            lease,
            sandboxes: Mutex::new(sandboxes),
            guest_runs: Mutex::new(BTreeMap::new()),
            guest_finished: Mutex::new(BTreeSet::new()),
        })
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn lease_path(&self) -> &Path {
        self.lease.path()
    }

    /// Handle one parsed request, returning the structured response envelope.
    pub fn handle_request(&self, request: RuntimeRequest) -> RuntimeResponse {
        let op_id = request.op_id.clone();
        match self.process_request(&request) {
            Ok(receipt) => RuntimeResponse::Ok {
                op_id,
                receipt: Box::new(receipt),
            },
            Err(error) => RuntimeResponse::Error { op_id, error },
        }
    }

    /// Parse and handle one control line (newline already stripped), mapping
    /// malformed JSON/shape errors to structured `InvalidRequest` responses.
    pub fn handle_line(&self, line: &str) -> String {
        self.handle_line_bytes(line.as_bytes())
    }

    pub fn handle_line_bytes(&self, line: &[u8]) -> String {
        if line.len() > MAX_CONTROL_LINE_BYTES {
            return malformed_response_line(format!(
                "request line is {} bytes, over the {MAX_CONTROL_LINE_BYTES}-byte limit",
                line.len()
            ));
        }
        let response = match std::str::from_utf8(line) {
            Err(_) => malformed_response(
                fallback_operation_id(),
                "request line is not valid UTF-8".into(),
            ),
            Ok(text) => {
                let text = text.trim_end_matches('\r');
                match serde_json::from_str::<RuntimeRequest>(text) {
                    Ok(request) => self.handle_request(request),
                    Err(error) => malformed_response(
                        extract_operation_id(text),
                        format!("malformed request: {error}"),
                    ),
                }
            }
        };
        serde_json::to_string(&response).expect("runtime response serializes")
    }

    fn reject_phase2_not_implemented(&self, request: &RuntimeRequest) -> Result<(), RuntimeError> {
        if let OperationBody::Create { config } = &request.body {
            if config.pool.fc_warm != 0 && config.mem.capture == CaptureMode::FsOnly {
                return Err(RuntimeError::NotImplemented {
                    feature: "warm pool in fs_only v1 mode (live_deferred only)".into(),
                });
            }
        }
        Ok(())
    }

    fn reject_fs_only_memory_ops(
        &self,
        capture_mode: CaptureMode,
        request: &RuntimeRequest,
    ) -> Result<(), RuntimeError> {
        if capture_mode != CaptureMode::FsOnly {
            return Ok(());
        }
        match &request.body {
            OperationBody::Land { .. } | OperationBody::ForceLand { .. } => {
                Err(RuntimeError::NotImplemented {
                    feature: "memory land in fs_only v1 mode (live_deferred only)".into(),
                })
            }
            OperationBody::Restore { .. } => Err(RuntimeError::NotImplemented {
                feature: "restore in fs_only v1 mode (live_deferred only)".into(),
            }),
            OperationBody::Fork { .. } => Err(RuntimeError::NotImplemented {
                feature: "fork in fs_only v1 mode (live_deferred only)".into(),
            }),
            OperationBody::Rollback {
                mode: ResumeMode::Restore,
                ..
            } => Err(RuntimeError::NotImplemented {
                feature: "rollback mode=restore in fs_only v1 mode (live_deferred only)".into(),
            }),
            _ => Ok(()),
        }
    }

    fn guest_run_request(
        &self,
        request: &RuntimeRequest,
        options: &GuestRunOptions,
    ) -> Result<Receipt, RuntimeError> {
        let key = (
            request.sandbox.sandbox_id.as_str().to_string(),
            request.sandbox.generation,
        );
        let config = {
            let table = lock_unpoisoned(&self.sandboxes);
            let slot = table.get(&key).ok_or_else(|| RuntimeError::InvalidState {
                state: SandboxState::Created,
                operation: OperationKind::GuestRun,
                reason: "unknown sandbox handle; create the sandbox first".into(),
            })?;
            let inner = lock_unpoisoned(&slot.inner);
            if inner.state != SandboxState::Running {
                return Err(RuntimeError::InvalidState {
                    state: inner.state,
                    operation: OperationKind::GuestRun,
                    reason: "guest_run requires Running state".into(),
                });
            }
            inner
                .config
                .clone()
                .ok_or_else(|| RuntimeError::InvalidState {
                    state: inner.state,
                    operation: OperationKind::GuestRun,
                    reason: "sandbox has no configuration".into(),
                })?
        };
        if lock_unpoisoned(&self.guest_finished).contains(&key) {
            return Err(RuntimeError::InvalidState {
                state: SandboxState::Running,
                operation: OperationKind::GuestRun,
                reason: "guest_run is one-shot per Runtime service generation".into(),
            });
        }
        let shutdown = Arc::new(AtomicBool::new(false));
        {
            let mut active = lock_unpoisoned(&self.guest_runs);
            if active.contains_key(&key) {
                return Err(RuntimeError::Busy {
                    state: SandboxState::Running,
                });
            }
            active.insert(key.clone(), Arc::clone(&shutdown));
        }
        let _guard = GuestRunGuard {
            active: &self.guest_runs,
            key: key.clone(),
        };
        let result = run_guest(
            self,
            request,
            config,
            options.clone(),
            Arc::clone(&shutdown),
        );
        lock_unpoisoned(&self.guest_finished).insert(key);
        let receipt = result?;
        Ok(Receipt::GuestRun(Box::new(receipt)))
    }

    fn cancel_guest_run(&self, key: &SandboxKey) {
        if let Some(shutdown) = lock_unpoisoned(&self.guest_runs).get(key) {
            shutdown.store(true, Ordering::SeqCst);
        }
    }

    fn cancel_all_guest_runs(&self) {
        for shutdown in lock_unpoisoned(&self.guest_runs).values() {
            shutdown.store(true, Ordering::SeqCst);
        }
    }

    fn process_request(&self, request: &RuntimeRequest) -> Result<Receipt, RuntimeError> {
        request.validate()?;
        if let OperationBody::GuestRun { options } = &request.body {
            return self.guest_run_request(request, options);
        }
        self.reject_phase2_not_implemented(request)?;
        let kind = request.body.kind();
        let parent_key = (
            request.sandbox.sandbox_id.as_str().to_string(),
            request.sandbox.generation,
        );
        let mut lock_keys: Vec<SandboxKey> = vec![parent_key.clone()];
        if let OperationBody::Fork { children, .. } = &request.body {
            for child in children {
                let key = (child.sandbox_id.as_str().to_string(), child.generation);
                if !lock_keys.contains(&key) {
                    lock_keys.push(key);
                }
            }
        }
        // Deterministic per-sandbox lock order: every multi-sandbox
        // operation (Fork) acquires all involved sandbox locks sorted by key,
        // so two concurrent forks can never deadlock each other.
        lock_keys.sort();
        let mut key_to_index: BTreeMap<SandboxKey, usize> = BTreeMap::new();
        let mut slots: Vec<Arc<SandboxSlot>> = Vec::with_capacity(lock_keys.len());
        let mut missing_child: Option<SandboxKey> = None;
        {
            let mut table = lock_unpoisoned(&self.sandboxes);
            for key in &lock_keys {
                if let Some(slot) = table.get(key) {
                    key_to_index.insert(key.clone(), slots.len());
                    slots.push(Arc::clone(slot));
                } else if *key == parent_key && matches!(request.body, OperationBody::Create { .. })
                {
                    let slot_dir = slot_dir_for(&self.state_dir, &request.sandbox);
                    let slot = Arc::new(SandboxSlot::new(request.sandbox.clone(), slot_dir));
                    table.insert(key.clone(), Arc::clone(&slot));
                    key_to_index.insert(key.clone(), slots.len());
                    slots.push(slot);
                } else if *key == parent_key {
                    return Err(RuntimeError::InvalidState {
                        state: SandboxState::Created,
                        operation: kind,
                        reason: "unknown sandbox handle; create the sandbox first".into(),
                    });
                } else if missing_child.is_none() {
                    missing_child = Some(key.clone());
                }
            }
        }
        let mut op_guards: Vec<std::sync::MutexGuard<'_, ()>> = Vec::with_capacity(slots.len());
        for locked_slot in &slots {
            match locked_slot.op_lock.try_lock() {
                Ok(guard) => op_guards.push(guard),
                Err(std::sync::TryLockError::WouldBlock) => {
                    let state = lock_unpoisoned(&locked_slot.inner).state;
                    return Err(RuntimeError::Busy { state });
                }
                Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                    op_guards.push(poisoned.into_inner())
                }
            }
        }
        let _op_guards = op_guards;
        let parent_index = key_to_index[&parent_key];
        let slot = Arc::clone(&slots[parent_index]);
        let recorded = load_operation_records(&slot, &request.op_id).map_err(RuntimeError::from)?;
        let (state, capture_mode, committed, pending_capture, boundaries_blocked) = {
            let inner = lock_unpoisoned(&slot.inner);
            (
                inner.state,
                inner.capture_mode,
                inner.committed_checkpoints.clone(),
                inner.pending_capture(),
                inner.boundaries_blocked,
            )
        };
        self.reject_fs_only_memory_ops(capture_mode, request)?;
        let ctx = OperationContext {
            state,
            capture_mode,
            pending: pending_capture.as_ref(),
            committed_checkpoints: &committed,
            recorded_operations: &recorded,
            busy: false,
        };
        let transition = match plan_operation(&ctx, request)? {
            OperationPlan::Replay { receipt, .. } => return Ok(*receipt),
            OperationPlan::Apply(transition) => transition,
        };
        if boundaries_blocked && matches!(kind, OperationKind::Checkpoint | OperationKind::Fork) {
            let reason = if kind == OperationKind::Fork {
                "subsequent fork boundaries are blocked after a retained-capture dirty-failure resume; restore the last published checkpoint or start a new swap-safe root"
            } else {
                "subsequent checkpoint boundaries are blocked after a retained-capture dirty-failure resume; restore the last published checkpoint or start a new swap-safe root"
            };
            return Err(RuntimeError::InvalidState {
                state,
                operation: kind,
                reason: reason.into(),
            });
        }
        if let Some(child_key) = missing_child {
            return Err(RuntimeError::InvalidState {
                state: SandboxState::Created,
                operation: kind,
                reason: format!(
                    "unknown fork child sandbox handle {} generation {}; pre-create the child with Create first",
                    child_key.0, child_key.1
                ),
            });
        }
        if matches!(request.body, OperationBody::Stop | OperationBody::Kill) {
            self.cancel_guest_run(&parent_key);
        }
        match &request.body {
            OperationBody::Status => self.status_request(&slot, request),
            OperationBody::Create { config } => {
                self.apply_create(&slot, request, config, &recorded)
            }
            OperationBody::Start => self.apply_start(&slot, request, transition.to, &recorded),
            OperationBody::Checkpoint if capture_mode == CaptureMode::LiveDeferred => {
                self.apply_live_checkpoint(&slot, request, transition.to, &recorded)
            }
            OperationBody::Checkpoint => {
                self.apply_checkpoint(&slot, request, transition.to, &recorded)
            }
            OperationBody::Land { artifact } | OperationBody::ForceLand { artifact } => {
                let force = matches!(request.body, OperationBody::ForceLand { .. });
                self.apply_live_land(&slot, request, artifact, force, transition.to, &recorded)
            }
            OperationBody::Rollback {
                target,
                mode: ResumeMode::Inplace,
            } => {
                self.apply_rollback_inplace(&slot, request, target, transition.to, &recorded, None)
            }
            OperationBody::GuestRollback {
                target,
                seq,
                resume_step,
            } => self.apply_rollback_inplace(
                &slot,
                request,
                target,
                transition.to,
                &recorded,
                Some((*seq, *resume_step)),
            ),
            OperationBody::Rollback {
                target,
                mode: ResumeMode::Restore,
            } => self.apply_restore(&slot, request, target, true, transition.to, &recorded),
            OperationBody::Restore { target } => {
                self.apply_restore(&slot, request, target, false, transition.to, &recorded)
            }
            OperationBody::Stop => self.apply_stop(
                &slot,
                request,
                OperationKind::Stop,
                transition.to,
                &recorded,
            ),
            OperationBody::Kill => self.apply_stop(
                &slot,
                request,
                OperationKind::Kill,
                transition.to,
                &recorded,
            ),
            OperationBody::Recover => self.apply_recover(&slot, request, transition.to, &recorded),
            OperationBody::Fork { parent, children } => self.apply_fork(
                &slot,
                request,
                parent,
                children,
                transition.to,
                &recorded,
                &slots,
                &key_to_index,
            ),
            OperationBody::GuestRun { .. } => {
                unreachable!("guest_run is handled before the operation lock")
            }
        }
    }

    fn config_and_paths(
        &self,
        slot: &SandboxSlot,
        operation: OperationKind,
    ) -> Result<(RuntimeConfigV1, SandboxPaths), RuntimeError> {
        let (config, state) = {
            let inner = lock_unpoisoned(&slot.inner);
            (inner.config.clone(), inner.state)
        };
        let Some(config) = config else {
            return Err(RuntimeError::InvalidState {
                state,
                operation,
                reason: "sandbox has no configuration".into(),
            });
        };
        let sockets = config
            .derived_sockets()
            .map_err(|error| RuntimeError::InvalidRequest {
                reason: error.to_string(),
            })?;
        let paths = SandboxPaths::from_config(&slot.slot_dir, &config, sockets);
        Ok((config, paths))
    }

    fn status_request(
        &self,
        slot: &SandboxSlot,
        request: &RuntimeRequest,
    ) -> Result<Receipt, RuntimeError> {
        let before = lock_unpoisoned(&slot.inner).clone();
        let Some(config) = before.config.clone() else {
            return Err(RuntimeError::InvalidState {
                state: before.state,
                operation: OperationKind::Status,
                reason: "sandbox has no configuration".into(),
            });
        };
        let sockets = config
            .derived_sockets()
            .map_err(|error| RuntimeError::InvalidRequest {
                reason: error.to_string(),
            })?;
        let paths = SandboxPaths::from_config(&slot.slot_dir, &config, sockets);
        let call = BackendCall {
            op_id: &request.op_id,
            handle: &slot.handle,
            config: &config,
            paths: &paths,
            last_published: before.last_published.as_ref(),
            committed_checkpoints: &before.committed_checkpoints,
            parent_store_layers: &before.parent_store_layers,
        };
        let outcome = self.backend.status(&call)?;
        let processes_running = outcome.processes_running;
        let mut next = before.clone();
        next.processes = outcome.processes;
        if !processes_running && status_requires_healthy_processes(before.state) {
            next.state = SandboxState::Failed;
        }
        if let Err(error) = persist_slot(slot, &next) {
            return Err(RuntimeError::from(error));
        }
        let state = next.state;
        let last_published = next.last_published.clone();
        let pending = next.pending_capture();
        let mut inner = lock_unpoisoned(&slot.inner);
        *inner = next;
        Ok(Receipt::Status(StatusReceipt {
            sandbox: slot.handle.clone(),
            state,
            capture_mode: before.capture_mode,
            last_published,
            pending,
        }))
    }

    fn execution_parent_layers(&self, config: &RuntimeConfigV1) -> Vec<PathBuf> {
        let Some(direct) = config.parent_store.clone() else {
            return Vec::new();
        };
        lock_unpoisoned(&self.sandboxes)
            .values()
            .find_map(|slot| {
                let inner = lock_unpoisoned(&slot.inner);
                let parent = inner.config.as_ref()?;
                if parent.store != direct {
                    return None;
                }
                let mut layers = vec![direct.clone()];
                layers.extend(effective_parent_store_layers(
                    parent,
                    &inner.parent_store_layers,
                ));
                Some(layers)
            })
            .unwrap_or_else(|| vec![direct])
    }

    fn apply_create(
        &self,
        slot: &SandboxSlot,
        request: &RuntimeRequest,
        config: &RuntimeConfigV1,
        recorded: &[RecordedOperation],
    ) -> Result<Receipt, RuntimeError> {
        let sockets = config
            .derived_sockets()
            .map_err(|error| RuntimeError::InvalidRequest {
                reason: error.to_string(),
            })?;
        let paths = SandboxPaths::from_config(&slot.slot_dir, config, sockets);
        let before = lock_unpoisoned(&slot.inner).clone();
        let parent_store_layers = if config.execution_seed.is_some() {
            self.execution_parent_layers(config)
        } else {
            config.parent_store.clone().into_iter().collect()
        };
        let mut preparing = before.clone();
        preparing.state = SandboxState::Preparing;
        preparing.config = Some(config.clone());
        preparing.capture_mode = config.mem.capture;
        preparing.parent_store_layers = parent_store_layers.clone();
        persist_slot(slot, &preparing).map_err(RuntimeError::from)?;
        {
            let mut inner = lock_unpoisoned(&slot.inner);
            *inner = preparing;
        }
        let call = BackendCall {
            op_id: &request.op_id,
            handle: &slot.handle,
            config,
            paths: &paths,
            last_published: None,
            committed_checkpoints: &[],
            parent_store_layers: &parent_store_layers,
        };
        let outcome = match self.backend.create(&call) {
            Ok(outcome) => outcome,
            Err(error) => {
                if config.execution_seed.is_some() {
                    mark_create_failed(slot);
                } else {
                    mark_failed(slot);
                }
                return Err(error);
            }
        };
        let receipt = Receipt::Lifecycle(LifecycleReceipt {
            op_id: request.op_id.clone(),
            sandbox: slot.handle.clone(),
            operation: OperationKind::Create,
            state: SandboxState::Preparing,
            timings: outcome.timings.clone(),
        });
        let mut next = before.clone();
        next.state = SandboxState::Preparing;
        next.config = Some(config.clone());
        next.capture_mode = config.mem.capture;
        next.parent_store_layers = parent_store_layers;
        next.processes = outcome.processes;
        commit_lifecycle_operation(
            slot,
            &before,
            next,
            &request.op_id,
            recorded,
            RecordedOperation {
                request: request.clone(),
                receipt: receipt.clone(),
            },
        )?;
        Ok(receipt)
    }

    fn apply_start(
        &self,
        slot: &SandboxSlot,
        request: &RuntimeRequest,
        final_state: SandboxState,
        recorded: &[RecordedOperation],
    ) -> Result<Receipt, RuntimeError> {
        let before = lock_unpoisoned(&slot.inner).clone();
        let (config, paths) = self.config_and_paths(slot, OperationKind::Start)?;
        let call = BackendCall {
            op_id: &request.op_id,
            handle: &slot.handle,
            config: &config,
            paths: &paths,
            last_published: before.last_published.as_ref(),
            committed_checkpoints: &before.committed_checkpoints,
            parent_store_layers: &before.parent_store_layers,
        };
        let outcome = match self.backend.start(&call) {
            Ok(outcome) => outcome,
            Err(error) => {
                mark_failed(slot);
                return Err(error);
            }
        };
        let receipt = Receipt::Lifecycle(LifecycleReceipt {
            op_id: request.op_id.clone(),
            sandbox: slot.handle.clone(),
            operation: OperationKind::Start,
            state: final_state,
            timings: outcome.timings.clone(),
        });
        let mut next = before.clone();
        next.state = final_state;
        next.processes = outcome.processes;
        commit_lifecycle_operation(
            slot,
            &before,
            next,
            &request.op_id,
            recorded,
            RecordedOperation {
                request: request.clone(),
                receipt: receipt.clone(),
            },
        )?;
        Ok(receipt)
    }

    fn apply_checkpoint(
        &self,
        slot: &SandboxSlot,
        request: &RuntimeRequest,
        intermediate: SandboxState,
        recorded: &[RecordedOperation],
    ) -> Result<Receipt, RuntimeError> {
        let before = lock_unpoisoned(&slot.inner).clone();
        {
            let mut inner = lock_unpoisoned(&slot.inner);
            inner.state = intermediate;
        }
        let (config, paths) = self.config_and_paths(slot, OperationKind::Checkpoint)?;
        let call = BackendCall {
            op_id: &request.op_id,
            handle: &slot.handle,
            config: &config,
            paths: &paths,
            last_published: before.last_published.as_ref(),
            committed_checkpoints: &before.committed_checkpoints,
            parent_store_layers: &before.parent_store_layers,
        };
        let outcome = match self.backend.checkpoint(&call) {
            Ok(outcome) => outcome,
            Err(error) => {
                mark_failed(slot);
                return Err(error);
            }
        };
        let checkpoint_ref = CheckpointRef {
            commit: outcome.commit,
            manifest: None,
            generation: slot.handle.generation,
        };
        if let Err(error) = checkpoint_ref.validate() {
            mark_failed(slot);
            return Err(error);
        }
        let checkpoint_receipt = CheckpointReceipt {
            op_id: request.op_id.clone(),
            sandbox: slot.handle.clone(),
            state: SandboxState::Running,
            commit: Some(outcome.commit),
            tree_root: outcome.tree_root,
            manifest: None,
            manifest_depth: None,
            runtime_snapshot_ref: None,
            runtime_compat: None,
            watermark: CheckpointWatermark::Published,
            timings: outcome.timings,
            lineage_advanced: outcome.lineage_advanced,
        };
        if let Err(error) = checkpoint_receipt.validate(CaptureMode::FsOnly) {
            mark_failed(slot);
            return Err(error);
        }
        let published = PublishedCheckpoint {
            commit: outcome.commit,
            tree: outcome.tree_root,
            manifest: None,
            manifest_depth: None,
            runtime_snapshot_ref: None,
            runtime_compat: None,
        };
        let receipt = Receipt::Checkpoint(checkpoint_receipt.clone());
        let mut next = before.clone();
        next.state = SandboxState::Running;
        if !next.committed_checkpoints.iter().any(|candidate| {
            candidate.commit == checkpoint_ref.commit
                && candidate.manifest == checkpoint_ref.manifest
        }) {
            next.committed_checkpoints.push(checkpoint_ref.clone());
        }
        if !next
            .cached_checkpoints
            .iter()
            .any(|candidate| candidate.commit == published.commit)
        {
            next.cached_checkpoints.push(published);
        }
        next.cached_head = Some(outcome.commit);
        next.cached_receipt = Some(checkpoint_receipt);
        next.last_published = Some(checkpoint_ref);
        next.processes = outcome.processes;
        commit_operation(
            slot,
            &before,
            next,
            &request.op_id,
            recorded,
            RecordedOperation {
                request: request.clone(),
                receipt: receipt.clone(),
            },
        )?;
        Ok(receipt)
    }

    fn apply_rollback_inplace(
        &self,
        slot: &SandboxSlot,
        request: &RuntimeRequest,
        target: &CheckpointRef,
        intermediate: SandboxState,
        recorded: &[RecordedOperation],
        guest_release: Option<(u64, Option<u64>)>,
    ) -> Result<Receipt, RuntimeError> {
        let before = lock_unpoisoned(&slot.inner).clone();
        {
            let mut inner = lock_unpoisoned(&slot.inner);
            inner.state = intermediate;
        }
        let (config, paths) = self.config_and_paths(slot, OperationKind::Rollback)?;
        let call = BackendCall {
            op_id: &request.op_id,
            handle: &slot.handle,
            config: &config,
            paths: &paths,
            last_published: before.last_published.as_ref(),
            committed_checkpoints: &before.committed_checkpoints,
            parent_store_layers: &before.parent_store_layers,
        };
        let outcome = match if let Some((seq, resume_step)) = guest_release {
            self.backend.rollback_guest(&call, target, seq, resume_step)
        } else {
            self.backend.rollback_inplace(&call, target)
        } {
            Ok(outcome) => outcome,
            Err(error) => {
                mark_failed(slot);
                return Err(error);
            }
        };
        let rollback_receipt = RollbackReceipt {
            op_id: request.op_id.clone(),
            sandbox: slot.handle.clone(),
            state: SandboxState::Running,
            target_commit: target.commit,
            target_manifest: target.manifest,
            mode: ResumeMode::Inplace,
            generation: outcome.generation,
            resume_token: outcome.resume_token,
            timings: outcome.timings,
        };
        if let Err(error) = rollback_receipt.validate() {
            mark_failed(slot);
            return Err(error);
        }
        let receipt = Receipt::Rollback(rollback_receipt);
        let mut next = before.clone();
        next.state = SandboxState::Running;
        next.last_published = Some(target.clone());
        next.cached_head = Some(target.commit);
        next.processes = outcome.processes;
        commit_rebuildable_operation(
            slot,
            &before,
            next,
            &request.op_id,
            recorded,
            RecordedOperation {
                request: request.clone(),
                receipt: receipt.clone(),
            },
        )?;
        Ok(receipt)
    }

    fn apply_stop(
        &self,
        slot: &SandboxSlot,
        request: &RuntimeRequest,
        operation: OperationKind,
        intermediate: SandboxState,
        recorded: &[RecordedOperation],
    ) -> Result<Receipt, RuntimeError> {
        // Stop/kill must always reach backend cleanup even if state
        // persistence is failing; keep the transitional state in memory only
        // and persist the terminal result after cleanup.
        let before = lock_unpoisoned(&slot.inner).clone();
        {
            let mut inner = lock_unpoisoned(&slot.inner);
            inner.state = intermediate;
        }
        let (config, paths) = self.config_and_paths(slot, operation)?;
        let call = BackendCall {
            op_id: &request.op_id,
            handle: &slot.handle,
            config: &config,
            paths: &paths,
            last_published: before.last_published.as_ref(),
            committed_checkpoints: &before.committed_checkpoints,
            parent_store_layers: &before.parent_store_layers,
        };
        let outcome = match if operation == OperationKind::Stop {
            self.backend.stop(&call)
        } else {
            self.backend.kill(&call)
        } {
            Ok(outcome) => outcome,
            Err(error) => {
                mark_failed(slot);
                return Err(error);
            }
        };
        let receipt = Receipt::Lifecycle(LifecycleReceipt {
            op_id: request.op_id.clone(),
            sandbox: slot.handle.clone(),
            operation,
            state: SandboxState::Stopped,
            timings: LifecycleTimings::default(),
        });
        let mut next = before.clone();
        next.state = SandboxState::Stopped;
        next.processes = outcome.processes;
        if next.capture_mode == CaptureMode::LiveDeferred {
            next.pending = None;
            next.memory_base = None;
            next.boundaries_blocked = false;
        }
        commit_operation(
            slot,
            &before,
            next,
            &request.op_id,
            recorded,
            RecordedOperation {
                request: request.clone(),
                receipt: receipt.clone(),
            },
        )?;
        Ok(receipt)
    }

    fn apply_recover(
        &self,
        slot: &SandboxSlot,
        request: &RuntimeRequest,
        final_state: SandboxState,
        recorded: &[RecordedOperation],
    ) -> Result<Receipt, RuntimeError> {
        let before = lock_unpoisoned(&slot.inner).clone();
        let (config, paths) = self.config_and_paths(slot, OperationKind::Recover)?;
        let call = BackendCall {
            op_id: &request.op_id,
            handle: &slot.handle,
            config: &config,
            paths: &paths,
            last_published: before.last_published.as_ref(),
            committed_checkpoints: &before.committed_checkpoints,
            parent_store_layers: &before.parent_store_layers,
        };
        let outcome = match self.backend.recover(&call, before.pending.as_ref()) {
            Ok(outcome) => outcome,
            Err(error) => {
                mark_failed(slot);
                return Err(error);
            }
        };
        let cache = RuntimeCacheState {
            sandbox: slot.handle.clone(),
            cached_head: before.cached_head,
            cached_checkpoints: before.cached_checkpoints.clone(),
            cached_receipt: before.cached_receipt.clone(),
            pending: before.pending_capture(),
        };
        let report = reconcile_recovery(&outcome.cas, &cache, outcome.pending_artifact);
        let committed: Vec<CheckpointRef> = report
            .checkpoints
            .iter()
            .map(|checkpoint| CheckpointRef {
                commit: checkpoint.commit,
                manifest: checkpoint.manifest,
                generation: slot.handle.generation,
            })
            .collect();
        let last_published = report.head.map(|head| {
            let manifest = report
                .checkpoints
                .iter()
                .find(|checkpoint| checkpoint.commit == head)
                .and_then(|checkpoint| checkpoint.manifest);
            CheckpointRef {
                commit: head,
                manifest,
                generation: slot.handle.generation,
            }
        });
        let cached_head = report.head;
        let cached_checkpoints = report.checkpoints.clone();
        let cache_rebuilt = report.cache_rebuilt;
        let mut next_pending = before.pending.clone();
        match &report.pending {
            PendingRecoveryOutcome::None => {}
            PendingRecoveryOutcome::Committed { .. } => {
                next_pending = None;
            }
            PendingRecoveryOutcome::Retryable { .. } => {
                if let Some(pending) = next_pending.as_mut() {
                    if outcome.pending_artifact == Some(PendingArtifactState::LiveRetainedCapture) {
                        // The generation and its retained capture are still
                        // live: preserve the VM/guest release state so a
                        // same-id Land retry completes the fence before
                        // publishing.
                        pending.capture_retained = true;
                    } else {
                        // No live VM remains after backend teardown; the
                        // pending artifact is a validated landed manifest.
                        pending.capture_retained = false;
                        pending.vm_paused = false;
                    }
                    pending.state = PendingState::Uncertain;
                }
            }
            PendingRecoveryOutcome::StopRestoreOrNewSafeRoot { reason } => {
                if let Some(pending) = next_pending.as_mut() {
                    pending.capture_retained = false;
                    pending.vm_paused = false;
                    pending.state = match reason {
                        crate::sandbox_runtime::PendingLossReason::Invalidated
                        | crate::sandbox_runtime::PendingLossReason::OperationMismatch => {
                            PendingState::Invalidated
                        }
                        crate::sandbox_runtime::PendingLossReason::Lost
                        | crate::sandbox_runtime::PendingLossReason::MissingArtifact => {
                            PendingState::Lost
                        }
                    };
                }
            }
        }
        let receipt = Receipt::Recovery(report);
        let recovered_state = outcome.recovered_state;
        let mut next = before.clone();
        next.state = recovered_state.unwrap_or(final_state);
        next.cached_head = cached_head;
        next.cached_checkpoints = cached_checkpoints;
        if cache_rebuilt {
            next.cached_receipt = None;
        }
        next.committed_checkpoints = committed;
        next.last_published = last_published;
        next.processes = outcome.processes;
        next.pending = next_pending;
        next.memory_base = match recovered_state {
            Some(SandboxState::Running) => before
                .pending
                .as_ref()
                .map(|record| CheckpointMemoryBase {
                    manifest: record.manifest,
                    depth: record.manifest_depth,
                })
                .or(before.memory_base),
            Some(SandboxState::CapturedPending) => before.memory_base,
            _ => None,
        };
        commit_operation(
            slot,
            &before,
            next,
            &request.op_id,
            recorded,
            RecordedOperation {
                request: request.clone(),
                receipt: receipt.clone(),
            },
        )?;
        Ok(receipt)
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_fork(
        &self,
        slot: &Arc<SandboxSlot>,
        request: &RuntimeRequest,
        parent_checkpoint: &CheckpointRef,
        child_handles: &[SandboxHandle],
        intermediate: SandboxState,
        recorded: &[RecordedOperation],
        slots: &[Arc<SandboxSlot>],
        key_to_index: &BTreeMap<SandboxKey, usize>,
    ) -> Result<Receipt, RuntimeError> {
        let before = lock_unpoisoned(&slot.inner).clone();
        let (config, paths) = self.config_and_paths(slot, OperationKind::Fork)?;
        let parent_manifest =
            parent_checkpoint
                .manifest
                .ok_or_else(|| RuntimeError::InvalidState {
                    state: before.state,
                    operation: OperationKind::Fork,
                    reason: "fork parent checkpoint has no landed memory manifest".into(),
                })?;
        let parent_layers = effective_parent_store_layers(&config, &before.parent_store_layers);
        let mut child_indices: Vec<usize> = Vec::with_capacity(child_handles.len());
        let mut child_befores: Vec<SandboxInner> = Vec::with_capacity(child_handles.len());
        let mut child_specs: Vec<ForkChildCall> = Vec::with_capacity(child_handles.len());
        let mut child_layers_list: Vec<Vec<PathBuf>> = Vec::with_capacity(child_handles.len());
        let mut seen_handles: BTreeSet<SandboxKey> = BTreeSet::new();
        let mut seen_sandbox_dirs: BTreeSet<PathBuf> = BTreeSet::new();
        let mut seen_socket_dirs: BTreeSet<PathBuf> = BTreeSet::new();
        let mut seen_stores: BTreeSet<PathBuf> = BTreeSet::new();
        seen_sandbox_dirs.insert(config.sandbox_dir.clone());
        seen_socket_dirs.insert(config.socket_dir.clone());
        seen_stores.insert(config.store.clone());
        for parent_layer in &parent_layers {
            seen_stores.insert(parent_layer.clone());
        }
        for handle in child_handles {
            let key = (handle.sandbox_id.as_str().to_string(), handle.generation);
            if !seen_handles.insert(key.clone()) {
                return Err(RuntimeError::InvalidRequest {
                    reason: format!(
                        "duplicate fork child handle {} generation {} in request",
                        handle.sandbox_id.as_str(),
                        handle.generation
                    ),
                });
            }
            if handle.sandbox_id == slot.handle.sandbox_id {
                return Err(RuntimeError::InvalidRequest {
                    reason: format!(
                        "fork child {} reuses the parent sandbox id",
                        handle.sandbox_id.as_str()
                    ),
                });
            }
            let Some(&index) = key_to_index.get(&key) else {
                return Err(RuntimeError::InvalidRequest {
                    reason: format!(
                        "fork child {} generation {} is not registered in the sandbox table",
                        handle.sandbox_id.as_str(),
                        handle.generation
                    ),
                });
            };
            let child_slot = &slots[index];
            let child_before = lock_unpoisoned(&child_slot.inner).clone();
            if child_before.state != SandboxState::Preparing {
                return Err(RuntimeError::InvalidState {
                    state: child_before.state,
                    operation: OperationKind::Fork,
                    reason: format!(
                        "fork child {} generation {} must be a pre-created Preparing sandbox (state {:?})",
                        child_slot.handle.sandbox_id.as_str(),
                        child_slot.handle.generation,
                        child_before.state
                    ),
                });
            }
            if child_before.pending.is_some() {
                return Err(RuntimeError::InvalidState {
                    state: child_before.state,
                    operation: OperationKind::Fork,
                    reason: "fork child has a pending capture; resolve it before fork".into(),
                });
            }
            let Some(child_config) = child_before.config.clone() else {
                return Err(RuntimeError::InvalidRequest {
                    reason: format!(
                        "fork child {} has no typed configuration; pre-create it with a Create request",
                        child_slot.handle.sandbox_id.as_str()
                    ),
                });
            };
            child_config
                .validate()
                .map_err(|error| RuntimeError::InvalidRequest {
                    reason: error.to_string(),
                })?;
            let sockets =
                child_config
                    .derived_sockets()
                    .map_err(|error| RuntimeError::InvalidRequest {
                        reason: error.to_string(),
                    })?;
            let child_paths =
                SandboxPaths::from_config(&child_slot.slot_dir, &child_config, sockets);
            let chain = validate_fork_child_config(
                &config,
                &parent_layers,
                &child_config,
                &child_paths,
                &mut seen_sandbox_dirs,
                &mut seen_socket_dirs,
                &mut seen_stores,
            )?;
            child_indices.push(index);
            child_befores.push(child_before);
            child_layers_list.push(chain.clone());
            child_specs.push(ForkChildCall {
                handle: child_slot.handle.clone(),
                config: child_config,
                paths: child_paths,
                parent_store_layers: chain,
            });
        }

        // Mark the parent and all children Forking (persisted for children so
        // a crash mid-fork classifies them Failed; in-memory state also makes
        // any external request observe Busy(Forking)).
        {
            let mut inner = lock_unpoisoned(&slot.inner);
            inner.state = intermediate;
        }
        for (position, &index) in child_indices.iter().enumerate() {
            let child_slot = &slots[index];
            let mut next = child_befores[position].clone();
            next.state = SandboxState::Forking;
            next.parent_store_layers = child_layers_list[position].clone();
            if let Err(error) = persist_slot(child_slot, &next) {
                for (restore_pos, &restore_index) in child_indices.iter().enumerate() {
                    let restore_slot = &slots[restore_index];
                    let restore_inner = child_befores[restore_pos].clone();
                    let _ = persist_slot(restore_slot, &restore_inner);
                    *lock_unpoisoned(&restore_slot.inner) = restore_inner;
                }
                {
                    let mut inner = lock_unpoisoned(&slot.inner);
                    *inner = before.clone();
                }
                return Err(RuntimeError::from(error));
            }
            {
                let mut inner = lock_unpoisoned(&child_slot.inner);
                *inner = next;
            }
        }

        let call = BackendCall {
            op_id: &request.op_id,
            handle: &slot.handle,
            config: &config,
            paths: &paths,
            last_published: before.last_published.as_ref(),
            committed_checkpoints: &before.committed_checkpoints,
            parent_store_layers: &parent_layers,
        };
        let outcome = match self.backend.fork(&call, parent_checkpoint, &child_specs) {
            Ok(outcome) => outcome,
            Err(error) => {
                // The backend contract guarantees an Err leaves every child
                // untouched (no family serve, no child processes started).
                for (position, &index) in child_indices.iter().enumerate() {
                    let child_slot = &slots[index];
                    let restore = child_befores[position].clone();
                    let _ = persist_slot(child_slot, &restore);
                    *lock_unpoisoned(&child_slot.inner) = restore;
                }
                {
                    let mut inner = lock_unpoisoned(&slot.inner);
                    *inner = before.clone();
                }
                return Err(error);
            }
        };
        if outcome.children.len() != child_handles.len() {
            return Err(RuntimeError::InvalidRequest {
                reason: format!(
                    "fork backend returned {} child outcomes for {} children",
                    outcome.children.len(),
                    child_handles.len()
                ),
            });
        }
        let mut receipt_children: Vec<ChildForkResult> = Vec::with_capacity(child_handles.len());
        for (position, child_outcome) in outcome.children.iter().enumerate() {
            if child_outcome.handle != child_specs[position].handle {
                return Err(RuntimeError::InvalidRequest {
                    reason: format!(
                        "fork backend child outcome order mismatch at child {position}: got {} generation {}, expected {} generation {}",
                        child_outcome.handle.sandbox_id.as_str(),
                        child_outcome.handle.generation,
                        child_specs[position].handle.sandbox_id.as_str(),
                        child_specs[position].handle.generation
                    ),
                });
            }
            receipt_children.push(ChildForkResult {
                handle: child_outcome.handle.clone(),
                outcome: child_outcome.outcome.clone(),
                load_us: child_outcome.load_us,
                timings: child_outcome.timings.clone(),
            });
        }
        let receipt = ForkReceipt {
            op_id: request.op_id.clone(),
            sandbox: slot.handle.clone(),
            state: SandboxState::Running,
            parent_checkpoint: parent_checkpoint.clone(),
            children: receipt_children,
            family_serve: outcome.family_serve.clone(),
            timings_us: outcome.timings_us,
            timings: outcome.timings.clone(),
        };
        receipt.validate()?;

        // Persist each child slot outcome before recording the parent receipt.
        let mut child_persist_error: Option<RuntimeError> = None;
        for (position, child_outcome) in outcome.children.iter().enumerate() {
            let child_slot = &slots[child_indices[position]];
            let mut next = child_befores[position].clone();
            next.parent_store_layers = child_layers_list[position].clone();
            next.pending = None;
            next.boundaries_blocked = false;
            match &child_outcome.outcome {
                ChildForkOutcome::Loaded { .. } => {
                    next.state = SandboxState::Running;
                    next.processes = child_outcome.processes.clone();
                    let checkpoint_ref = CheckpointRef {
                        commit: parent_checkpoint.commit,
                        manifest: Some(parent_manifest),
                        generation: child_slot.handle.generation,
                    };
                    next.last_published = Some(checkpoint_ref.clone());
                    next.committed_checkpoints = vec![checkpoint_ref];
                    next.cached_head = Some(parent_checkpoint.commit);
                    next.cached_checkpoints = vec![PublishedCheckpoint {
                        commit: parent_checkpoint.commit,
                        tree: outcome.parent_tree,
                        manifest: Some(parent_manifest),
                        manifest_depth: Some(outcome.manifest_depth),
                        runtime_snapshot_ref: Some(parent_manifest),
                        runtime_compat: Some(outcome.runtime_compat.clone()),
                    }];
                    next.cached_receipt = None;
                    next.memory_base = Some(CheckpointMemoryBase {
                        manifest: parent_manifest,
                        depth: outcome.manifest_depth,
                    });
                }
                ChildForkOutcome::Failed { .. } => {
                    next.state = SandboxState::Failed;
                    next.processes = child_outcome.processes.clone();
                    next.last_published = None;
                    next.committed_checkpoints.clear();
                    next.cached_head = None;
                    next.cached_checkpoints.clear();
                    next.cached_receipt = None;
                    next.memory_base = None;
                }
            }
            if let Err(error) = persist_slot(child_slot, &next) {
                let mut failed = next.clone();
                failed.state = SandboxState::Failed;
                failed.last_published = None;
                failed.committed_checkpoints.clear();
                failed.cached_head = None;
                failed.cached_checkpoints.clear();
                failed.cached_receipt = None;
                failed.memory_base = None;
                let _ = persist_slot(child_slot, &failed);
                {
                    let mut inner = lock_unpoisoned(&child_slot.inner);
                    *inner = failed;
                }
                child_persist_error.get_or_insert(RuntimeError::from(error));
                continue;
            }
            {
                let mut inner = lock_unpoisoned(&child_slot.inner);
                *inner = next;
            }
        }
        if let Some(error) = child_persist_error {
            let mut fence = before.clone();
            fence.state = SandboxState::Failed;
            fence.processes = outcome.parent_processes;
            preserve_post_effect_fence(slot, &fence);
            return Err(error);
        }

        let fork_receipt = Receipt::Fork(receipt);
        let mut next = before.clone();
        next.state = SandboxState::Running;
        next.processes = outcome.parent_processes;
        let mut fence = next.clone();
        fence.state = SandboxState::Failed;
        commit_post_effect_operation(
            slot,
            next,
            fence,
            &request.op_id,
            recorded,
            RecordedOperation {
                request: request.clone(),
                receipt: fork_receipt.clone(),
            },
        )?;
        Ok(fork_receipt)
    }

    fn apply_live_checkpoint(
        &self,
        slot: &SandboxSlot,
        request: &RuntimeRequest,
        intermediate: SandboxState,
        recorded: &[RecordedOperation],
    ) -> Result<Receipt, RuntimeError> {
        let before = lock_unpoisoned(&slot.inner).clone();
        {
            let mut inner = lock_unpoisoned(&slot.inner);
            inner.state = intermediate;
        }
        let (config, paths) = self.config_and_paths(slot, OperationKind::Checkpoint)?;
        let call = BackendCall {
            op_id: &request.op_id,
            handle: &slot.handle,
            config: &config,
            paths: &paths,
            last_published: before.last_published.as_ref(),
            committed_checkpoints: &before.committed_checkpoints,
            parent_store_layers: &before.parent_store_layers,
        };
        let live_call = LiveCheckpointCall {
            call,
            memory_base: before.memory_base,
        };
        let mut observer = ServiceLiveObserver::new(slot, FetchState::NotIssued);
        match self.backend.checkpoint_live(&live_call, &mut observer) {
            Ok(outcome) => self.finish_live_publication(
                slot,
                request,
                &before,
                outcome,
                observer.pending.clone(),
                recorded,
            ),
            Err(error) => Err(self.settle_live_error(slot, &before, error, &observer)),
        }
    }

    fn apply_live_land(
        &self,
        slot: &SandboxSlot,
        request: &RuntimeRequest,
        artifact: &crate::sandbox_runtime::CapturedArtifactRef,
        force: bool,
        intermediate: SandboxState,
        recorded: &[RecordedOperation],
    ) -> Result<Receipt, RuntimeError> {
        let before = lock_unpoisoned(&slot.inner).clone();
        let Some(pending_record) = before.pending.clone() else {
            return Err(mark_live_failed_state(slot, before));
        };
        if pending_record.operation_id != request.op_id
            || pending_record.artifact_ref() != *artifact
        {
            return Err(RuntimeError::InvalidState {
                state: before.state,
                operation: OperationKind::Land,
                reason: "land request does not match the retained pending operation/artifact"
                    .into(),
            });
        }
        {
            let mut inner = lock_unpoisoned(&slot.inner);
            inner.state = intermediate;
        }
        let (config, paths) = self.config_and_paths(slot, OperationKind::Land)?;
        let call = BackendCall {
            op_id: &request.op_id,
            handle: &slot.handle,
            config: &config,
            paths: &paths,
            last_published: before.last_published.as_ref(),
            committed_checkpoints: &before.committed_checkpoints,
            parent_store_layers: &before.parent_store_layers,
        };
        let mut observer = ServiceLiveObserver::new(slot, pending_record.dirty_fetch);
        match self
            .backend
            .land_pending(&call, &pending_record, force, &mut observer)
        {
            Ok(outcome) => self.finish_live_publication(
                slot,
                request,
                &before,
                outcome,
                observer.pending.clone(),
                recorded,
            ),
            Err(error) => Err(self.settle_live_error(slot, &before, error, &observer)),
        }
    }

    fn finish_live_publication(
        &self,
        slot: &SandboxSlot,
        request: &RuntimeRequest,
        before: &SandboxInner,
        outcome: BackendLiveCheckpointOutcome,
        landed: Option<PendingCheckpointRecord>,
        recorded: &[RecordedOperation],
    ) -> Result<Receipt, RuntimeError> {
        let kind = request.body.kind();
        let Some(pending_record) = landed else {
            return Err(RuntimeError::InvalidState {
                state: SandboxState::CapturedPending,
                operation: kind,
                reason: "live checkpoint backend did not report a landed pending artifact".into(),
            });
        };
        if pending_record.state != PendingState::Landed {
            return Err(RuntimeError::InvalidState {
                state: SandboxState::CapturedPending,
                operation: kind,
                reason: "live publication requires the captured artifact to be landed first".into(),
            });
        }
        if pending_record.operation_id != request.op_id
            || pending_record.manifest != outcome.manifest
            || pending_record.manifest_depth != outcome.manifest_depth
            || pending_record.tree != outcome.tree_root
        {
            return Err(RuntimeError::InvalidState {
                state: SandboxState::CapturedPending,
                operation: kind,
                reason: "published checkpoint identity does not match the landed pending artifact"
                    .into(),
            });
        }
        if outcome.commit.is_zero() || outcome.tree_root.is_zero() || outcome.manifest.is_zero() {
            return Err(RuntimeError::InvalidRequest {
                reason: "published live checkpoint commit, tree, and manifest must be non-zero"
                    .into(),
            });
        }
        let published = PublishedCheckpoint {
            commit: outcome.commit,
            tree: outcome.tree_root,
            manifest: Some(outcome.manifest),
            manifest_depth: Some(outcome.manifest_depth),
            runtime_snapshot_ref: Some(outcome.manifest),
            runtime_compat: Some(outcome.runtime_compat.clone()),
        };
        let pending_capture = pending_record.to_pending_capture();
        let publish_ctx = OperationContext {
            state: SandboxState::CapturedPending,
            capture_mode: CaptureMode::LiveDeferred,
            pending: Some(&pending_capture),
            committed_checkpoints: &before.committed_checkpoints,
            recorded_operations: recorded,
            busy: false,
        };
        let _publish_transition = complete_publish(&publish_ctx, &pending_capture, &published)?;
        let already_known = before.committed_checkpoints.iter().any(|candidate| {
            candidate.commit == outcome.commit && candidate.manifest == Some(outcome.manifest)
        }) || before
            .last_published
            .as_ref()
            .is_some_and(|candidate| candidate.commit == outcome.commit);
        let lineage_advanced = outcome.lineage_advanced && !already_known;
        let checkpoint_receipt = CheckpointReceipt {
            op_id: request.op_id.clone(),
            sandbox: slot.handle.clone(),
            state: SandboxState::CapturedLanded,
            commit: Some(outcome.commit),
            tree_root: outcome.tree_root,
            manifest: Some(outcome.manifest),
            manifest_depth: Some(outcome.manifest_depth),
            runtime_snapshot_ref: Some(outcome.manifest),
            runtime_compat: Some(outcome.runtime_compat),
            watermark: CheckpointWatermark::Published,
            timings: outcome.timings,
            lineage_advanced,
        };
        checkpoint_receipt.validate(CaptureMode::LiveDeferred)?;
        let checkpoint_ref = CheckpointRef {
            commit: outcome.commit,
            manifest: Some(outcome.manifest),
            generation: slot.handle.generation,
        };
        let receipt = Receipt::Checkpoint(checkpoint_receipt.clone());
        let mut next = before.clone();
        next.state = if matches!(before.state, SandboxState::Stopped | SandboxState::Failed) {
            SandboxState::Stopped
        } else {
            SandboxState::Running
        };
        next.pending = None;
        next.boundaries_blocked =
            before.boundaries_blocked || pending_record.blocked_subsequent_boundaries;
        next.memory_base = Some(CheckpointMemoryBase {
            manifest: outcome.manifest,
            depth: outcome.manifest_depth,
        });
        if !next.committed_checkpoints.iter().any(|candidate| {
            candidate.commit == checkpoint_ref.commit
                && candidate.manifest == checkpoint_ref.manifest
        }) {
            next.committed_checkpoints.push(checkpoint_ref.clone());
        }
        if !next
            .cached_checkpoints
            .iter()
            .any(|candidate| candidate.commit == published.commit)
        {
            next.cached_checkpoints.push(published);
        }
        next.cached_head = Some(outcome.commit);
        next.cached_receipt = Some(checkpoint_receipt);
        next.last_published = Some(checkpoint_ref);
        next.processes = outcome.processes;
        let mut fence = next.clone();
        fence.state = SandboxState::Failed;
        fence.pending = Some(pending_record);
        commit_post_effect_operation(
            slot,
            next,
            fence,
            &request.op_id,
            recorded,
            RecordedOperation {
                request: request.clone(),
                receipt: receipt.clone(),
            },
        )?;
        Ok(receipt)
    }

    fn settle_live_error(
        &self,
        slot: &SandboxSlot,
        before: &SandboxInner,
        error: RuntimeError,
        observer: &ServiceLiveObserver<'_>,
    ) -> RuntimeError {
        if observer.pending.is_some() {
            let mut inner = lock_unpoisoned(&slot.inner);
            if inner.state != SandboxState::CapturedPending && inner.state != SandboxState::Stopped
            {
                inner.state = SandboxState::CapturedPending;
                let _ = persist_slot(slot, &inner);
            }
            return error;
        }
        if observer.resume_fence == Some(false) {
            let mut failed = before.clone();
            failed.state = SandboxState::Failed;
            let _ = persist_slot(slot, &failed);
            let mut inner = lock_unpoisoned(&slot.inner);
            *inner = failed;
            return error;
        }
        if observer.resume_fence == Some(true) && observer.dirty_fetch == FetchState::NotIssued {
            {
                let mut inner = lock_unpoisoned(&slot.inner);
                *inner = before.clone();
            }
            let _ = persist_slot(slot, before);
            return error;
        }
        let capture_retained = before
            .pending
            .as_ref()
            .map(|pending| pending.to_pending_capture().artifact_retryable())
            .unwrap_or(false);
        let context = CleanupContext {
            dirty_fetch: observer.dirty_fetch,
            capture_retained,
        };
        let policy = error.cleanup(&context);
        let mut next = before.clone();
        match policy {
            CleanupPolicy::NoStateChange | CleanupPolicy::ConfirmLeaseRelease => {
                let mut inner = lock_unpoisoned(&slot.inner);
                *inner = before.clone();
                if inner.pending.is_some() {
                    let _ = persist_slot(slot, &inner);
                }
            }
            CleanupPolicy::BestEffortResumeFence | CleanupPolicy::DiscardRootCaptureResumeFence => {
                if observer.resume_fence == Some(true) {
                    let mut inner = lock_unpoisoned(&slot.inner);
                    *inner = before.clone();
                    let _ = persist_slot(slot, &inner);
                } else {
                    next.state = SandboxState::Failed;
                    next.pending = None;
                    let _ = persist_slot(slot, &next);
                    let mut inner = lock_unpoisoned(&slot.inner);
                    *inner = next;
                }
            }
            CleanupPolicy::RetainPendingSameArtifactOrStopRestore => {
                next.state = SandboxState::CapturedPending;
                let mut inner = lock_unpoisoned(&slot.inner);
                *inner = next;
                let _ = persist_slot(slot, &inner);
            }
            _ => {
                next.state = SandboxState::Failed;
                next.pending = before.pending.clone();
                let _ = persist_slot(slot, &next);
                let mut inner = lock_unpoisoned(&slot.inner);
                *inner = next;
            }
        }
        error
    }

    fn apply_restore(
        &self,
        slot: &SandboxSlot,
        request: &RuntimeRequest,
        target: &CheckpointRef,
        as_rollback: bool,
        intermediate: SandboxState,
        recorded: &[RecordedOperation],
    ) -> Result<Receipt, RuntimeError> {
        let before = lock_unpoisoned(&slot.inner).clone();
        {
            let mut inner = lock_unpoisoned(&slot.inner);
            inner.state = intermediate;
        }
        let kind = request.body.kind();
        let (config, paths) = self.config_and_paths(slot, kind)?;
        let call = BackendCall {
            op_id: &request.op_id,
            handle: &slot.handle,
            config: &config,
            paths: &paths,
            last_published: before.last_published.as_ref(),
            committed_checkpoints: &before.committed_checkpoints,
            parent_store_layers: &before.parent_store_layers,
        };
        let outcome = match self.backend.restore(&call, target) {
            Ok(outcome) => outcome,
            Err(error) => {
                // Abort-restore keeps published truth: if the old generation
                // is still alive (failure before the destructive stop), the
                // sandbox returns to its prior state and pending capture; a
                // failure after stopping/reaping leaves Failed with no live
                // processes and no pending artifact.
                let still_running = self
                    .backend
                    .status(&call)
                    .map(|outcome| outcome.processes_running)
                    .unwrap_or(false);
                let settled = if still_running {
                    before.clone()
                } else {
                    let mut failed = before.clone();
                    failed.state = SandboxState::Failed;
                    failed.pending = None;
                    failed.memory_base = None;
                    failed
                };
                let _ = persist_slot(slot, &settled);
                let mut inner = lock_unpoisoned(&slot.inner);
                *inner = settled;
                return Err(error);
            }
        };
        let Some(manifest) = target.manifest else {
            return Err(RuntimeError::InvalidState {
                state: before.state,
                operation: kind,
                reason: "restore target checkpoint has no landed memory manifest".into(),
            });
        };
        let receipt = if as_rollback {
            Receipt::Rollback(RollbackReceipt {
                op_id: request.op_id.clone(),
                sandbox: slot.handle.clone(),
                state: SandboxState::Running,
                target_commit: target.commit,
                target_manifest: target.manifest,
                mode: ResumeMode::Restore,
                generation: outcome.generation,
                resume_token: outcome.resume_token,
                timings: outcome.timings,
            })
        } else {
            Receipt::Restore(RestoreReceipt {
                op_id: request.op_id.clone(),
                sandbox: slot.handle.clone(),
                state: SandboxState::Running,
                target_commit: target.commit,
                target_manifest: target.manifest,
                mode: ResumeMode::Restore,
                generation: outcome.generation,
                resume_token: outcome.resume_token,
                timings: outcome.timings,
            })
        };
        match &receipt {
            Receipt::Rollback(rollback) => rollback.validate()?,
            Receipt::Restore(restore) => restore.validate()?,
            _ => unreachable!("restore receipt shape"),
        }
        let mut next = before.clone();
        next.state = SandboxState::Running;
        next.pending = None;
        next.boundaries_blocked = false;
        next.memory_base = Some(CheckpointMemoryBase {
            manifest,
            depth: outcome.manifest_depth,
        });
        next.last_published = Some(target.clone());
        next.cached_head = Some(target.commit);
        next.processes = outcome.processes;
        let mut fence = next.clone();
        fence.state = SandboxState::Failed;
        fence.pending = None;
        fence.memory_base = None;
        commit_post_effect_operation(
            slot,
            next,
            fence,
            &request.op_id,
            recorded,
            RecordedOperation {
                request: request.clone(),
                receipt: receipt.clone(),
            },
        )?;
        Ok(receipt)
    }
}

fn mark_live_failed_state(slot: &SandboxSlot, before: SandboxInner) -> RuntimeError {
    let mut failed = before;
    failed.state = SandboxState::Failed;
    let _ = persist_slot(slot, &failed);
    let mut inner = lock_unpoisoned(&slot.inner);
    *inner = failed;
    RuntimeError::InvalidState {
        state: SandboxState::Failed,
        operation: OperationKind::Land,
        reason: "land requires a captured pending artifact".into(),
    }
}

struct ServiceLiveObserver<'a> {
    slot: &'a SandboxSlot,
    pending: Option<PendingCheckpointRecord>,
    dirty_fetch: FetchState,
    resume_fence: Option<bool>,
}

impl<'a> ServiceLiveObserver<'a> {
    fn new(slot: &'a SandboxSlot, dirty_fetch: FetchState) -> Self {
        Self {
            slot,
            pending: None,
            dirty_fetch,
            resume_fence: None,
        }
    }
}

impl LiveTransactionObserver for ServiceLiveObserver<'_> {
    fn pending_updated(&mut self, record: &PendingCheckpointRecord) -> Result<(), RuntimeError> {
        record.validate()?;
        let mut inner = lock_unpoisoned(&self.slot.inner);
        if inner.state != SandboxState::Stopped {
            inner.state = SandboxState::CapturedPending;
        }
        inner.pending = Some(record.clone());
        if record.blocked_subsequent_boundaries {
            inner.boundaries_blocked = true;
        }
        persist_slot(self.slot, &inner).map_err(RuntimeError::from)?;
        self.pending = Some(record.clone());
        self.dirty_fetch = record.dirty_fetch;
        Ok(())
    }

    fn pending_cleared(&mut self) -> Result<(), RuntimeError> {
        let mut inner = lock_unpoisoned(&self.slot.inner);
        inner.pending = None;
        if inner.state == SandboxState::CapturedPending {
            inner.state = SandboxState::Running;
        }
        persist_slot(self.slot, &inner).map_err(RuntimeError::from)?;
        self.pending = None;
        Ok(())
    }

    fn dirty_fetch_updated(&mut self, state: FetchState) {
        self.dirty_fetch = state;
    }

    fn resume_fence(&mut self, resumed: bool) {
        self.resume_fence = Some(resumed);
    }
}

fn fallback_operation_id() -> OperationId {
    OperationId::new(FALLBACK_OPERATION_ID).expect("static fallback operation id is valid")
}

fn extract_operation_id(text: &str) -> OperationId {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|value| {
            value
                .get("op_id")
                .and_then(|value| value.as_str())
                .and_then(|value| OperationId::new(value).ok())
        })
        .unwrap_or_else(fallback_operation_id)
}

fn malformed_response(op_id: OperationId, reason: String) -> RuntimeResponse {
    RuntimeResponse::Error {
        op_id,
        error: RuntimeError::InvalidRequest { reason },
    }
}

fn malformed_response_line(reason: String) -> String {
    serde_json::to_string(&malformed_response(fallback_operation_id(), reason))
        .expect("malformed error response serializes")
}

// ---------------------------------------------------------------------------
// Line-oriented UDS server with a fixed worker pool
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct RuntimeServerConfig {
    pub socket_path: PathBuf,
    pub workers: usize,
}

impl RuntimeServerConfig {
    pub fn new(socket_path: impl Into<PathBuf>, workers: usize) -> Self {
        Self {
            socket_path: socket_path.into(),
            workers,
        }
    }
}

/// Cloneable shutdown handle. Signalling it sets the latch and pokes the
/// acceptor's eventfd so a blocked `poll(2)` returns immediately.
#[derive(Clone)]
pub struct ShutdownFlag {
    flag: Arc<AtomicBool>,
    wake: Option<Weak<OwnedFd>>,
}

impl ShutdownFlag {
    fn new(wake: Option<Weak<OwnedFd>>) -> Self {
        Self {
            flag: Arc::new(AtomicBool::new(false)),
            wake,
        }
    }

    pub fn signal(&self) {
        self.flag.store(true, Ordering::SeqCst);
        if let Some(wake) = &self.wake {
            if let Some(fd) = wake.upgrade() {
                poke_eventfd(fd.as_raw_fd());
            }
        }
    }

    pub fn is_signaled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

/// Fault-injection handle for accept-loop regression tests. Triggering it
/// makes the acceptor report a fatal `SocketIo` error and exit its outer
/// serve loop (draining workers and unlinking the socket) instead of
/// spinning on a persistent accept failure.
#[derive(Clone)]
pub struct AcceptErrorInjector {
    flag: Arc<AtomicBool>,
    wake: Option<Weak<OwnedFd>>,
}

impl AcceptErrorInjector {
    pub fn trigger(&self) {
        self.flag.store(true, Ordering::SeqCst);
        if let Some(wake) = &self.wake {
            if let Some(fd) = wake.upgrade() {
                poke_eventfd(fd.as_raw_fd());
            }
        }
    }
}

fn make_wake_eventfd() -> Option<OwnedFd> {
    // SAFETY: plain syscall returning a new owned fd.
    let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if fd < 0 {
        None
    } else {
        // SAFETY: eventfd returned a fresh descriptor owned by us.
        Some(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

fn poke_eventfd(fd: RawFd) {
    if fd < 0 {
        return;
    }
    let one: u64 = 1;
    // SAFETY: eventfd expects an 8-byte counter write.
    unsafe { libc::write(fd, (&one as *const u64).cast(), 8) };
}

struct Job {
    stream: UnixStream,
    line: Vec<u8>,
}

struct WorkerPool {
    tx: Option<SyncSender<Job>>,
    handles: Vec<JoinHandle<()>>,
    service: Arc<RuntimeService>,
}

impl WorkerPool {
    fn new(
        workers: usize,
        service: Arc<RuntimeService>,
        wake: Option<Arc<OwnedFd>>,
    ) -> Result<Self, ProcessError> {
        let (tx, rx) = mpsc::sync_channel::<Job>(workers * DEFAULT_WORKER_QUEUE_DEPTH);
        let rx = Arc::new(Mutex::new(rx));
        let mut handles: Vec<JoinHandle<()>> = Vec::with_capacity(workers);
        for index in 0..workers {
            let rx = Arc::clone(&rx);
            let service = Arc::clone(&service);
            let wake = wake.clone();
            let handle = match thread::Builder::new()
                .name(format!("agentvfs-sandbox-{index}"))
                .spawn(move || loop {
                    let job = {
                        let rx = lock_unpoisoned(&rx);
                        rx.recv()
                    };
                    let Ok(job) = job else { break };
                    let response = service.handle_line_bytes(&job.line);
                    let mut stream = job.stream;
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.write_all(b"\n");
                    let _ = stream.flush();
                    if let Some(wake) = &wake {
                        poke_eventfd(wake.as_raw_fd());
                    }
                }) {
                Ok(handle) => handle,
                Err(error) => {
                    drop(tx);
                    for handle in handles {
                        let _ = handle.join();
                    }
                    return Err(ProcessError::SpawnFailed {
                        program: "agentvfs-sandbox-worker".into(),
                        reason: error.to_string(),
                    });
                }
            };
            handles.push(handle);
        }
        Ok(Self {
            tx: Some(tx),
            handles,
            service,
        })
    }

    fn try_execute(&self, job: Job) -> bool {
        matches!(self.tx.as_ref().map(|tx| tx.try_send(job)), Some(Ok(())))
    }

    fn shutdown(&mut self) {
        self.service.cancel_all_guest_runs();
        self.tx.take();
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct PendingConn {
    stream: UnixStream,
    pending: Vec<u8>,
}

#[derive(Clone, Copy)]
enum PollSlot {
    Wake,
    Listener,
    Conn(usize),
}

fn complete_line(conn: &mut PendingConn) -> Option<Result<Vec<u8>, String>> {
    let position = conn.pending.iter().position(|byte| *byte == b'\n')?;
    let mut line: Vec<u8> = conn.pending.drain(..=position).collect();
    line.pop();
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    if line.len() > MAX_CONTROL_LINE_BYTES {
        Some(Err(format!(
            "request line is {} bytes, over the {MAX_CONTROL_LINE_BYTES}-byte limit",
            line.len()
        )))
    } else {
        Some(Ok(line))
    }
}

/// Queue a complete line on the fixed worker pool. Returns `true` when the
/// connection should be closed (queued or unusable); on a full queue the
/// line is restored for a later wake-triggered retry.
fn queue_line(pool: &WorkerPool, conn: &mut PendingConn, line: Vec<u8>) -> bool {
    let Ok(stream) = conn.stream.try_clone() else {
        return true;
    };
    if pool.try_execute(Job {
        stream,
        line: line.clone(),
    }) {
        return true;
    }
    let mut restore = line;
    restore.push(b'\n');
    conn.pending.splice(0..0, restore);
    false
}

fn write_direct_error(conn: &PendingConn, reason: String) {
    if let Ok(mut stream) = conn.stream.try_clone() {
        let response = malformed_response_line(reason);
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.write_all(b"\n");
        let _ = stream.flush();
    }
}

/// Bound control socket plus its fixed worker pool. Call [`RuntimeServer::serve`]
/// to run the non-blocking poll acceptor until shutdown.
pub struct RuntimeServer {
    socket_path: PathBuf,
    listener: UnixListener,
    shutdown: ShutdownFlag,
    accept_error: Arc<AtomicBool>,
    wake: Option<Arc<OwnedFd>>,
    pool: WorkerPool,
}

impl Drop for RuntimeServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket_path);
    }
}

impl RuntimeServer {
    /// Validate/bind the control socket with stale-probe semantics: a live
    /// listener is refused (`SocketLive`), a provably stale socket file is
    /// cleared and rebound, and a non-socket path is refused. The bound file
    /// is chmod `0600`.
    pub fn bind(
        config: RuntimeServerConfig,
        service: Arc<RuntimeService>,
    ) -> Result<Self, ProcessError> {
        if config.workers == 0 || config.workers > MAX_SERVER_WORKERS {
            return Err(ProcessError::InvalidSpec {
                reason: format!("worker count must be in 1..={MAX_SERVER_WORKERS}"),
            });
        }
        validate_socket_path(&config.socket_path)?;
        if let Some(parent) = config.socket_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|error| ProcessError::SocketIo {
                    path: config.socket_path.display().to_string(),
                    reason: format!("create parent: {error}"),
                })?;
            }
        }
        match probe_unix_socket(&config.socket_path)? {
            SocketProbe::Absent => {}
            SocketProbe::Stale => {
                clear_stale_socket(&config.socket_path)?;
            }
            SocketProbe::Live => {
                return Err(ProcessError::SocketLive {
                    path: config.socket_path.display().to_string(),
                })
            }
            SocketProbe::NotSocket { .. } => {
                return Err(ProcessError::SocketNotSocket {
                    path: config.socket_path.display().to_string(),
                })
            }
        }
        let listener =
            UnixListener::bind(&config.socket_path).map_err(|error| ProcessError::SocketIo {
                path: config.socket_path.display().to_string(),
                reason: error.to_string(),
            })?;
        if let Err(error) =
            fs::set_permissions(&config.socket_path, fs::Permissions::from_mode(0o600))
        {
            let _ = fs::remove_file(&config.socket_path);
            return Err(ProcessError::SocketIo {
                path: config.socket_path.display().to_string(),
                reason: format!("chmod 0600: {error}"),
            });
        }
        if let Err(error) = listener.set_nonblocking(true) {
            let _ = fs::remove_file(&config.socket_path);
            return Err(ProcessError::SocketIo {
                path: config.socket_path.display().to_string(),
                reason: format!("set_nonblocking: {error}"),
            });
        }
        let wake = make_wake_eventfd().map(Arc::new);
        let shutdown = ShutdownFlag::new(wake.as_ref().map(Arc::downgrade));
        let accept_error = Arc::new(AtomicBool::new(false));
        let pool = match WorkerPool::new(config.workers, Arc::clone(&service), wake.clone()) {
            Ok(pool) => pool,
            Err(error) => {
                let _ = fs::remove_file(&config.socket_path);
                return Err(error);
            }
        };
        Ok(Self {
            socket_path: config.socket_path,
            listener,
            shutdown,
            accept_error,
            wake,
            pool,
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn shutdown_flag(&self) -> ShutdownFlag {
        self.shutdown.clone()
    }

    pub fn accept_error_injector(&self) -> AcceptErrorInjector {
        AcceptErrorInjector {
            flag: Arc::clone(&self.accept_error),
            wake: self.wake.as_ref().map(Arc::downgrade),
        }
    }

    /// Run the acceptor until the shutdown flag is signalled. On exit all
    /// queued/in-flight requests drain, workers are joined, the listening
    /// socket is unlinked, and the eventfd is closed. Fatal accept errors
    /// leave the outer loop with a diagnostic `SocketIo` error.
    pub fn serve(mut self) -> Result<(), ProcessError> {
        let mut connections: BTreeMap<usize, PendingConn> = BTreeMap::new();
        let mut next_id = 0usize;
        let mut serve_error: Option<ProcessError> = None;
        'serve: loop {
            if self.shutdown.is_signaled() {
                break;
            }
            if self.accept_error.load(Ordering::SeqCst) {
                serve_error = Some(ProcessError::SocketIo {
                    path: self.socket_path.display().to_string(),
                    reason: "injected accept error".into(),
                });
                break 'serve;
            }
            // Retry any lines restored after a full worker queue. This runs
            // at the top of each poll iteration, which is woken by a worker
            // poking the eventfd as soon as queue space frees up.
            let queued_retry: Vec<usize> = connections
                .iter()
                .filter(|(_, conn)| conn.pending.contains(&b'\n'))
                .map(|(id, _)| *id)
                .collect();
            for id in queued_retry {
                let mut drop_conn = false;
                if let Some(conn) = connections.get_mut(&id) {
                    match complete_line(conn) {
                        Some(Ok(line)) => drop_conn = queue_line(&self.pool, conn, line),
                        Some(Err(reason)) => {
                            write_direct_error(conn, reason);
                            drop_conn = true;
                        }
                        None => {}
                    }
                }
                if drop_conn {
                    connections.remove(&id);
                }
            }
            let mut fds: Vec<libc::pollfd> = Vec::with_capacity(connections.len() + 2);
            let mut slots: Vec<PollSlot> = Vec::with_capacity(connections.len() + 2);
            if let Some(wake) = &self.wake {
                fds.push(libc::pollfd {
                    fd: wake.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
                slots.push(PollSlot::Wake);
            }
            if connections.len() < MAX_PENDING_CONNECTIONS {
                fds.push(libc::pollfd {
                    fd: self.listener.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
                slots.push(PollSlot::Listener);
            }
            for id in connections.keys() {
                if let Some(conn) = connections.get(id) {
                    fds.push(libc::pollfd {
                        fd: conn.stream.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    });
                    slots.push(PollSlot::Conn(*id));
                }
            }
            // SAFETY: every fd in the poll set is owned by this loop.
            let ready =
                unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, POLL_TIMEOUT_MS) };
            if ready < 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    serve_error = Some(ProcessError::SocketIo {
                        path: self.socket_path.display().to_string(),
                        reason: format!("poll: {error}"),
                    });
                    break;
                }
                continue;
            }
            for (index, pfd) in fds.iter().enumerate() {
                if pfd.revents == 0 {
                    continue;
                }
                match slots[index] {
                    PollSlot::Wake => {
                        if let Some(wake) = &self.wake {
                            let mut counter = [0u8; 8];
                            // SAFETY: eventfd read of 8 bytes into a stack buffer.
                            unsafe { libc::read(wake.as_raw_fd(), counter.as_mut_ptr().cast(), 8) };
                        }
                    }
                    PollSlot::Listener => loop {
                        if connections.len() >= MAX_PENDING_CONNECTIONS {
                            break;
                        }
                        if self.accept_error.load(Ordering::SeqCst) {
                            serve_error = Some(ProcessError::SocketIo {
                                path: self.socket_path.display().to_string(),
                                reason: "injected accept error".into(),
                            });
                            break 'serve;
                        }
                        match self.listener.accept() {
                            Ok((stream, _)) => {
                                let _ = stream.set_read_timeout(Some(Duration::from_millis(
                                    SOCKET_IO_TIMEOUT_MS,
                                )));
                                let _ = stream.set_write_timeout(Some(Duration::from_millis(
                                    SOCKET_IO_TIMEOUT_MS,
                                )));
                                connections.insert(
                                    next_id,
                                    PendingConn {
                                        stream,
                                        pending: Vec::new(),
                                    },
                                );
                                next_id = next_id.wrapping_add(1);
                            }
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                            Err(error) => {
                                serve_error = Some(ProcessError::SocketIo {
                                    path: self.socket_path.display().to_string(),
                                    reason: format!("accept: {error}"),
                                });
                                break 'serve;
                            }
                        }
                    },
                    PollSlot::Conn(id) => {
                        let mut drop_conn = false;
                        let mut dispatch: Option<Vec<u8>> = None;
                        let mut direct_error: Option<String> = None;
                        if let Some(conn) = connections.get_mut(&id) {
                            let mut chunk = [0u8; READ_CHUNK_BYTES];
                            match conn.stream.read(&mut chunk) {
                                Ok(0) => drop_conn = true,
                                Ok(read) => {
                                    conn.pending.extend_from_slice(&chunk[..read]);
                                    match complete_line(conn) {
                                        Some(Ok(line)) => dispatch = Some(line),
                                        Some(Err(reason)) => direct_error = Some(reason),
                                        None => {
                                            if conn.pending.len() > MAX_CONTROL_LINE_BYTES {
                                                direct_error = Some(format!(
                                                    "request exceeds the {MAX_CONTROL_LINE_BYTES}-byte limit"
                                                ));
                                            }
                                        }
                                    }
                                }
                                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                                Err(_) => drop_conn = true,
                            }
                        }
                        if let Some(reason) = direct_error {
                            if let Some(conn) = connections.get(&id) {
                                write_direct_error(conn, reason);
                            }
                            drop_conn = true;
                        }
                        if let Some(line) = dispatch {
                            if let Some(conn) = connections.get_mut(&id) {
                                drop_conn = queue_line(&self.pool, conn, line);
                            } else {
                                drop_conn = true;
                            }
                        }
                        if drop_conn {
                            connections.remove(&id);
                        }
                    }
                }
            }
        }
        self.pool.shutdown();
        drop(connections);
        let _ = fs::remove_file(&self.socket_path);
        match serve_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

// ---------------------------------------------------------------------------
// One-shot line client helper
// ---------------------------------------------------------------------------

/// Send one newline-terminated request line, read the single response line
/// (through connection close), and return it without the trailing newline.
pub fn one_shot_line(socket_path: &Path, line: &str) -> io::Result<String> {
    let mut stream = UnixStream::connect(socket_path)?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let mut payload = line.as_bytes().to_vec();
    payload.push(b'\n');
    stream.write_all(&payload)?;
    stream.flush()?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response)?;
    let text = String::from_utf8(response).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "runtime sent a non-UTF-8 response",
        )
    })?;
    let trimmed = text.trim_end_matches(['\n', '\r']);
    if trimmed.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "runtime closed without a response",
        ));
    }
    Ok(trimmed.lines().next().unwrap_or("").to_string())
}

/// Send one typed [`RuntimeRequest`] and decode its [`RuntimeResponse`].
pub fn one_shot_request(
    socket_path: &Path,
    request: &RuntimeRequest,
) -> io::Result<RuntimeResponse> {
    let line = serde_json::to_string(request)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let response = one_shot_line(socket_path, &line)?;
    serde_json::from_str(&response).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid runtime response: {error}"),
        )
    })
}
