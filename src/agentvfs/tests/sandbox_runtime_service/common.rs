use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;
use std::time::Instant;

use agentvfs::commit::RuntimeCompat;
use agentvfs::hash::{hash_to_hex, object_hash, Hash};
use agentvfs::sandbox_runtime::sandbox_runtime_service::{
    BackendCall, BackendCheckpointOutcome, BackendCreateOutcome, BackendForkChildOutcome,
    BackendForkOutcome, BackendLiveCheckpointOutcome, BackendRecoverOutcome, BackendRestoreOutcome,
    BackendRollbackOutcome, BackendStartOutcome, BackendStatusOutcome, BackendStopOutcome,
    ForkChildCall, LiveCheckpointCall, LiveTransactionObserver, SandboxBackend,
};
use agentvfs::sandbox_runtime::{
    parse_v1_config_value, CasTruth, CheckpointRef, CheckpointTimings, DirtyMode, FetchState,
    ForkChildTimings, ForkTimings, LifecycleReceipt, LifecycleTimings, OperationBody, OperationId,
    PendingArtifactState, PendingCheckpointRecord, PendingManifestShape, PendingState,
    PublishedCheckpoint, Receipt, RecoveryTimings, ResumeToken, RootProofPhase, RuntimeConfigV1,
    RuntimeError, RuntimeRequest, RuntimeResponse, SandboxHandle, SandboxId, StoreConsistent,
    SwapProofFailure, RUNTIME_PROTOCOL_VERSION,
};
use agentvfs::sandbox_runtime_process::{process_identity, ProcessRecord, ProcessStateStore};
use serde_json::json;

/// All service test artifacts live under the mandated Phase 1 evidence root.
pub const DEFAULT_TEST_ROOT: &str = "/mnt/disk/pando-sandbox-runtime-phase1/service1";

static TEST_SERIAL: Mutex<()> = Mutex::new(());
static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn serial_guard() -> MutexGuard<'static, ()> {
    TEST_SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn test_root() -> PathBuf {
    match std::env::var_os("AGENTVFS_SERVICE_TEST_ROOT") {
        Some(root) => PathBuf::from(root),
        None => PathBuf::from(DEFAULT_TEST_ROOT),
    }
}

pub struct TestDir {
    path: PathBuf,
}

impl TestDir {
    pub fn new(name: &str) -> Self {
        let base = test_root().join("w");
        std::fs::create_dir_all(&base).expect("create test work root");
        let counter = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = base.join(format!("{name}-{}-{counter}", std::process::id()));
        std::fs::create_dir_all(&path).expect("create test dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("keeping failed test dir: {}", self.path.display());
            return;
        }
        if let Err(error) = std::fs::remove_dir_all(&self.path) {
            eprintln!("failed to remove test dir {}: {error}", self.path.display());
        }
    }
}

pub fn fs_only_config(dir: &TestDir) -> RuntimeConfigV1 {
    let socket_dir = dir.join("sock");
    let sandbox_dir = dir.join("sb");
    let store = dir.join("store");
    let bootstrap = dir.join("boot.rafs");
    let blobs = dir.join("blobs");
    let cache = dir.join("cache");
    let kernel = dir.join("vmlinux");
    let fc_sock = socket_dir.join("fc.sock");
    let value = json!({
        "sandbox_dir": sandbox_dir.to_string_lossy(),
        "store": store.to_string_lossy(),
        "branch": "main",
        "bootstrap": bootstrap.to_string_lossy(),
        "nydusd": {
            "binary": "/usr/bin/nydusd",
            "request_queues": 1,
            "entry_timeout_ms": 500,
            "attr_timeout_ms": 500,
            "blobs_dir": blobs.to_string_lossy(),
            "cache_dir": cache.to_string_lossy(),
        },
        "vmm": "firecracker",
        "firecracker": {
            "binary": "/usr/bin/firecracker",
            "kernel_image": kernel.to_string_lossy(),
            "vcpu_count": 1,
            "mem_size_mib": 512,
        },
        "mem": {"capture": "fs_only"},
        "socket_dir": socket_dir.to_string_lossy(),
        "agentvfs": {"fc_api_sock": fc_sock.to_string_lossy()},
    });
    let config = parse_v1_config_value(value).expect("test fs_only config validates");
    config.derived_sockets().expect("derived sockets valid");
    config
}

pub fn live_deferred_config(dir: &TestDir) -> RuntimeConfigV1 {
    let socket_dir = dir.join("sock");
    let value = json!({
        "sandbox_dir": dir.join("sb").to_string_lossy(),
        "store": dir.join("store").to_string_lossy(),
        "branch": "main",
        "rafs": dir.join("boot.rafs").to_string_lossy(),
        "bootstrap": dir.join("boot.rafs").to_string_lossy(),
        "nydusd": {"binary": "/usr/bin/nydusd"},
        "vmm": "firecracker",
        "mem": {
            "capture": "live_deferred",
            "land": "deferred",
            "dirty": "union",
            "prefault": "required",
            "root_guard": "swap_clean",
        },
        "socket_dir": socket_dir.to_string_lossy(),
    });
    parse_v1_config_value(value).expect("test live_deferred config validates")
}

pub fn handle(id: &str, generation: u64) -> SandboxHandle {
    SandboxHandle {
        sandbox_id: SandboxId::new(id).unwrap(),
        generation,
    }
}

pub fn request(op_id: &str, sandbox: &SandboxHandle, body: OperationBody) -> RuntimeRequest {
    RuntimeRequest {
        protocol_version: RUNTIME_PROTOCOL_VERSION,
        op_id: OperationId::new(op_id).unwrap(),
        sandbox: sandbox.clone(),
        body,
    }
}

pub fn create_request(
    op_id: &str,
    sandbox: &SandboxHandle,
    config: &RuntimeConfigV1,
) -> RuntimeRequest {
    request(
        op_id,
        sandbox,
        OperationBody::Create {
            config: Box::new(config.clone()),
        },
    )
}

pub fn expect_ok(response: RuntimeResponse) -> Receipt {
    match response {
        RuntimeResponse::Ok { receipt, .. } => *receipt,
        RuntimeResponse::Error { error, .. } => panic!("expected ok response, got error {error:?}"),
    }
}

pub fn expect_error(response: RuntimeResponse) -> RuntimeError {
    match response {
        RuntimeResponse::Ok { receipt, .. } => {
            panic!("expected error response, got receipt {receipt:?}")
        }
        RuntimeResponse::Error { error, .. } => error,
    }
}

pub fn expect_lifecycle(receipt: Receipt) -> LifecycleReceipt {
    match receipt {
        Receipt::Lifecycle(receipt) => receipt,
        other => panic!("expected lifecycle receipt, got {other:?}"),
    }
}

pub fn expect_status(receipt: Receipt) -> agentvfs::sandbox_runtime::StatusReceipt {
    match receipt {
        Receipt::Status(receipt) => receipt,
        other => panic!("expected status receipt, got {other:?}"),
    }
}

pub fn expect_checkpoint(receipt: Receipt) -> agentvfs::sandbox_runtime::CheckpointReceipt {
    match receipt {
        Receipt::Checkpoint(receipt) => receipt,
        other => panic!("expected checkpoint receipt, got {other:?}"),
    }
}

pub fn expect_rollback(receipt: Receipt) -> agentvfs::sandbox_runtime::RollbackReceipt {
    match receipt {
        Receipt::Rollback(receipt) => receipt,
        other => panic!("expected rollback receipt, got {other:?}"),
    }
}

pub fn expect_recovery(receipt: Receipt) -> agentvfs::sandbox_runtime::RecoveryReport {
    match receipt {
        Receipt::Recovery(report) => report,
        other => panic!("expected recovery receipt, got {other:?}"),
    }
}

pub fn wait_until<F>(timeout: Duration, mut condition: F) -> bool
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

// ---------------------------------------------------------------------------
// Configurable mock backend for service tests
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallKind {
    Create,
    Start,
    Status,
    Checkpoint,
    Land,
    Rollback,
    Restore,
    Stop,
    Kill,
    Recover,
    Fork,
}

#[derive(Clone, Debug)]
pub struct CallRecord {
    pub kind: CallKind,
    pub op_id: String,
    pub sandbox_id: String,
    pub generation: u64,
    pub target_commit: Option<Hash>,
    pub target_manifest: Option<Hash>,
    pub force: bool,
}

#[derive(Clone, Debug)]
pub enum LiveInjection {
    GuardRejected { resume_fence_ok: bool },
    PostFetchNoPending,
    PostFetchPending { blocked: bool },
    LandFailed,
    PublishConflict,
}

#[derive(Clone, Debug)]
pub enum LandInjection {
    PublishConflict,
    LandFailed,
}

#[derive(Default)]
struct GateInner {
    entered: bool,
    released: bool,
}

#[derive(Clone, Default)]
pub struct BlockGate {
    inner: Arc<(Mutex<GateInner>, Condvar)>,
}

impl BlockGate {
    pub fn wait_entered(&self, timeout: Duration) -> bool {
        let (mutex, condvar) = &*self.inner;
        let deadline = Instant::now() + timeout;
        let mut state = lock(mutex);
        loop {
            if state.entered {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, _) = condvar
                .wait_timeout(state, deadline.saturating_duration_since(now))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
        }
    }

    pub fn release(&self) {
        let (mutex, condvar) = &*self.inner;
        let mut state = lock(mutex);
        state.released = true;
        condvar.notify_all();
    }

    fn enter_and_wait(&self) {
        let (mutex, condvar) = &*self.inner;
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut state = lock(mutex);
        state.entered = true;
        condvar.notify_all();
        while !state.released {
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            let (guard, _) = condvar
                .wait_timeout(state, deadline.saturating_duration_since(now))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
        }
    }
}

struct GateSpec {
    kind: CallKind,
    sandbox_id: Option<String>,
    gate: BlockGate,
}

#[derive(Clone, Default)]
pub struct Rendezvous {
    inner: Arc<(Mutex<usize>, Condvar)>,
}

impl Rendezvous {
    pub fn new() -> Self {
        Self::default()
    }

    fn wait(&self, expected: usize, timeout: Duration) -> bool {
        let (mutex, condvar) = &*self.inner;
        let deadline = Instant::now() + timeout;
        let mut state = lock(mutex);
        *state += 1;
        condvar.notify_all();
        loop {
            if *state >= expected {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, _) = condvar
                .wait_timeout(state, deadline.saturating_duration_since(now))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
        }
    }
}

struct TestBackendState {
    calls: Vec<CallRecord>,
    counters: BTreeMap<(String, u64), u64>,
    checkpoints: BTreeMap<(String, u64), Vec<PublishedCheckpoint>>,
    heads: BTreeMap<(String, u64), Hash>,
    failures: Vec<(CallKind, RuntimeError)>,
    gates: Vec<GateSpec>,
    rendezvous: Option<(CallKind, usize, Rendezvous)>,
    cas_override: Option<CasTruth>,
    processes: Vec<ProcessRecord>,
    status_outcome: Option<(bool, Vec<ProcessRecord>)>,
    live_injection: Option<LiveInjection>,
    land_injection: Option<LandInjection>,
    restore_failure: Option<RuntimeError>,
    live_after_observer_gate: Option<BlockGate>,
    pending_artifact_override: Option<PendingArtifactState>,
    fork_children: Option<Vec<agentvfs::sandbox_runtime::ChildForkOutcome>>,
    start_process_update: Option<Vec<ProcessRecord>>,
}

pub struct TestBackend {
    state: Mutex<TestBackendState>,
}

impl Default for TestBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl TestBackend {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(TestBackendState {
                calls: Vec::new(),
                counters: BTreeMap::new(),
                checkpoints: BTreeMap::new(),
                heads: BTreeMap::new(),
                failures: Vec::new(),
                gates: Vec::new(),
                rendezvous: None,
                cas_override: None,
                processes: Vec::new(),
                status_outcome: None,
                live_injection: None,
                land_injection: None,
                restore_failure: None,
                live_after_observer_gate: None,
                pending_artifact_override: None,
                fork_children: None,
                start_process_update: None,
            }),
        }
    }

    pub fn with_processes(processes: Vec<ProcessRecord>) -> Self {
        let backend = Self::new();
        lock(&backend.state).processes = processes;
        backend
    }

    pub fn self_process_record(key: &str, role: &str) -> ProcessRecord {
        let identity = process_identity(std::process::id()).expect("own process identity");
        ProcessRecord::new(
            key,
            role,
            agentvfs::sandbox_runtime_process::ProcessStateStatus::Running,
        )
        .with_identity(identity)
    }

    pub fn calls(&self) -> Vec<CallRecord> {
        lock(&self.state).calls.clone()
    }

    pub fn call_count(&self, kind: CallKind) -> usize {
        lock(&self.state)
            .calls
            .iter()
            .filter(|call| call.kind == kind)
            .count()
    }

    pub fn fail_next(&self, kind: CallKind, error: RuntimeError) {
        lock(&self.state).failures.push((kind, error));
    }

    pub fn block_next(&self, kind: CallKind, sandbox_id: Option<&str>) -> BlockGate {
        let gate = BlockGate::default();
        lock(&self.state).gates.push(GateSpec {
            kind,
            sandbox_id: sandbox_id.map(|id| id.to_string()),
            gate: gate.clone(),
        });
        gate
    }

    pub fn set_rendezvous(&self, kind: CallKind, expected: usize) -> Rendezvous {
        let rendezvous = Rendezvous::new();
        lock(&self.state).rendezvous = Some((kind, expected, rendezvous.clone()));
        rendezvous
    }

    pub fn set_cas_truth(&self, cas: CasTruth) {
        lock(&self.state).cas_override = Some(cas);
    }

    pub fn set_status_outcome(&self, processes_running: bool, processes: Vec<ProcessRecord>) {
        lock(&self.state).status_outcome = Some((processes_running, processes));
    }

    pub fn inject_live(&self, injection: LiveInjection) {
        lock(&self.state).live_injection = Some(injection);
    }

    pub fn inject_land(&self, injection: LandInjection) {
        lock(&self.state).land_injection = Some(injection);
    }

    pub fn set_restore_failure(&self, error: Option<RuntimeError>) {
        lock(&self.state).restore_failure = error;
    }

    pub fn set_start_process_update(&self, processes: Vec<ProcessRecord>) {
        lock(&self.state).start_process_update = Some(processes);
    }

    pub fn set_fork_children(&self, outcomes: Vec<agentvfs::sandbox_runtime::ChildForkOutcome>) {
        lock(&self.state).fork_children = Some(outcomes);
    }

    pub fn block_live_after_observer(&self) -> BlockGate {
        let gate = BlockGate::default();
        lock(&self.state).live_after_observer_gate = Some(gate.clone());
        gate
    }

    pub fn set_pending_artifact_recovery(&self, state: Option<PendingArtifactState>) {
        lock(&self.state).pending_artifact_override = state;
    }

    fn key(call: &BackendCall<'_>) -> (String, u64) {
        (
            call.handle.sandbox_id.as_str().to_string(),
            call.handle.generation,
        )
    }

    fn enter(
        &self,
        kind: CallKind,
        call: &BackendCall<'_>,
        target_commit: Option<Hash>,
    ) -> Result<(), RuntimeError> {
        self.enter_full(kind, call, target_commit, None, false)
    }

    fn enter_full(
        &self,
        kind: CallKind,
        call: &BackendCall<'_>,
        target_commit: Option<Hash>,
        target_manifest: Option<Hash>,
        force: bool,
    ) -> Result<(), RuntimeError> {
        let record = CallRecord {
            kind,
            op_id: call.op_id.as_str().to_string(),
            sandbox_id: call.handle.sandbox_id.as_str().to_string(),
            generation: call.handle.generation,
            target_commit,
            target_manifest,
            force,
        };
        let (failure, gate, rendezvous) = {
            let mut state = lock(&self.state);
            state.calls.push(record);
            let failure = state
                .failures
                .iter()
                .position(|(failing_kind, _)| *failing_kind == kind)
                .map(|index| state.failures.remove(index).1);
            let sandbox_id = call.handle.sandbox_id.as_str().to_string();
            let gate = state
                .gates
                .iter()
                .position(|spec| {
                    spec.kind == kind
                        && spec
                            .sandbox_id
                            .as_deref()
                            .map(|expected| expected == sandbox_id)
                            .unwrap_or(true)
                })
                .map(|index| state.gates.remove(index).gate);
            let rendezvous = state
                .rendezvous
                .as_ref()
                .filter(|(rendezvous_kind, _, _)| *rendezvous_kind == kind)
                .map(|(_, expected, rendezvous)| (*expected, rendezvous.clone()));
            (failure, gate, rendezvous)
        };
        if let Some(error) = failure {
            return Err(error);
        }
        if let Some(gate) = gate {
            gate.enter_and_wait();
        }
        if let Some((expected, rendezvous)) = rendezvous {
            if !rendezvous.wait(expected, Duration::from_secs(5)) {
                return Err(RuntimeError::Timeout {
                    phase: "rendezvous".into(),
                    timeout_ms: 5_000,
                });
            }
        }
        Ok(())
    }

    fn processes(&self) -> Vec<ProcessRecord> {
        lock(&self.state).processes.clone()
    }
}

impl SandboxBackend for TestBackend {
    fn create(&self, call: &BackendCall<'_>) -> Result<BackendCreateOutcome, RuntimeError> {
        self.enter(CallKind::Create, call, None)?;
        Ok(BackendCreateOutcome {
            processes: self.processes(),
            timings: LifecycleTimings {
                setup_us: 1,
                nydusd_spawn_us: 2,
                nydusd_ready_us: 3,
                total_us: 6,
                ..LifecycleTimings::default()
            },
        })
    }

    fn start(&self, call: &BackendCall<'_>) -> Result<BackendStartOutcome, RuntimeError> {
        if let Some(processes) = lock(&self.state).start_process_update.take() {
            let store = ProcessStateStore::in_dir(&call.paths.state_dir);
            let mut record = store.read().expect("read start process update").expect("created state");
            record.processes = processes;
            record.touch();
            store.write(&record).expect("write start process update");
        }
        self.enter(CallKind::Start, call, None)?;
        Ok(BackendStartOutcome {
            processes: self.processes(),
            timings: LifecycleTimings {
                fc_spawn_us: 7,
                fc_api_ready_us: 8,
                machine_config_us: 9,
                boot_source_us: 10,
                fs_attach_us: 11,
                instance_start_us: 12,
                guest_ready_us: 13,
                total_us: 70,
                ..LifecycleTimings::default()
            },
        })
    }

    fn status(&self, call: &BackendCall<'_>) -> Result<BackendStatusOutcome, RuntimeError> {
        self.enter(CallKind::Status, call, None)?;
        let state = lock(&self.state);
        if let Some((processes_running, processes)) = &state.status_outcome {
            Ok(BackendStatusOutcome {
                processes_running: *processes_running,
                processes: processes.clone(),
            })
        } else {
            Ok(BackendStatusOutcome {
                processes_running: true,
                processes: state.processes.clone(),
            })
        }
    }

    fn checkpoint(&self, call: &BackendCall<'_>) -> Result<BackendCheckpointOutcome, RuntimeError> {
        self.enter(CallKind::Checkpoint, call, None)?;
        let key = Self::key(call);
        let mut state = lock(&self.state);
        let counter = state.counters.entry(key.clone()).or_insert(0);
        *counter += 1;
        let seed = format!("{}:{}:{}", key.0, key.1, *counter);
        let commit = object_hash(b"test-commit", seed.as_bytes());
        let tree_root = object_hash(b"test-tree", seed.as_bytes());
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
        let processes = state.processes.clone();
        Ok(BackendCheckpointOutcome {
            commit,
            tree_root,
            timings: CheckpointTimings::default(),
            lineage_advanced: true,
            processes,
        })
    }

    fn rollback_inplace(
        &self,
        call: &BackendCall<'_>,
        target: &CheckpointRef,
    ) -> Result<BackendRollbackOutcome, RuntimeError> {
        self.enter_full(
            CallKind::Rollback,
            call,
            Some(target.commit),
            target.manifest,
            false,
        )?;
        let key = Self::key(call);
        let mut state = lock(&self.state);
        state.heads.insert(key, target.commit);
        let resume_token = ResumeToken::new(format!("resume-{}", call.op_id)).map_err(|error| {
            RuntimeError::InvalidRequest {
                reason: error.to_string(),
            }
        })?;
        let processes = state.processes.clone();
        Ok(BackendRollbackOutcome {
            generation: call.handle.generation,
            resume_token,
            timings: RecoveryTimings::default(),
            processes,
        })
    }

    fn stop(&self, call: &BackendCall<'_>) -> Result<BackendStopOutcome, RuntimeError> {
        self.enter(CallKind::Stop, call, None)?;
        Ok(BackendStopOutcome {
            processes: Vec::new(),
        })
    }

    fn kill(&self, call: &BackendCall<'_>) -> Result<BackendStopOutcome, RuntimeError> {
        self.enter(CallKind::Kill, call, None)?;
        Ok(BackendStopOutcome {
            processes: Vec::new(),
        })
    }

    fn checkpoint_live(
        &self,
        call: &LiveCheckpointCall<'_>,
        observer: &mut dyn LiveTransactionObserver,
    ) -> Result<BackendLiveCheckpointOutcome, RuntimeError> {
        let bc = &call.call;
        self.enter(CallKind::Checkpoint, bc, None)?;
        let injection = lock(&self.state).live_injection.take();
        let key = Self::key(bc);
        let counter = {
            let mut state = lock(&self.state);
            let counter = state.counters.entry(key.clone()).or_insert(0);
            *counter += 1;
            *counter
        };
        let seed = format!("live:{}:{}:{}", key.0, key.1, counter);
        let manifest = object_hash(b"test-live-manifest", seed.as_bytes());
        let tree = object_hash(b"test-live-tree", seed.as_bytes());
        let tail = object_hash(b"test-live-tail", seed.as_bytes());
        let mem_size = bc
            .config
            .firecracker
            .as_ref()
            .map(|fc| fc.mem_size_mib * 1024 * 1024)
            .unwrap_or(4096);
        let expected_old = Some(object_hash(b"test-live-old", seed.as_bytes()));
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
        let make_record = |state: PendingState,
                           vm_paused: bool,
                           dirty_fetch: FetchState,
                           blocked: bool,
                           capture_retained: bool| {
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
                    .join(format!("vmstate-{}.bin", hash_to_hex(&manifest))),
                store: bc.config.store.clone(),
                dirty_parent,
                dirty_fetch,
                state,
                vm_paused,
                resumed_at_ns: if vm_paused { None } else { Some(1) },
                blocked_subsequent_boundaries: blocked,
                capture_retained,
                quiesce: None,
                vm_resumed: !vm_paused,
                guest_released: !vm_paused,
                detail: None,
            }
        };
        match injection {
            Some(LiveInjection::GuardRejected { resume_fence_ok }) => {
                observer.dirty_fetch_updated(FetchState::NotIssued);
                observer.resume_fence(resume_fence_ok);
                return Err(RuntimeError::SwapProofUnavailable {
                    phase: RootProofPhase::PostCapture,
                    failure: SwapProofFailure::MissingProof {
                        phase: RootProofPhase::PostCapture,
                    },
                });
            }
            Some(LiveInjection::PostFetchNoPending) => {
                observer.dirty_fetch_updated(FetchState::Uncertain);
                return Err(RuntimeError::PostFetchUncertain {
                    detail: "injected post-fetch failure".into(),
                });
            }
            Some(LiveInjection::PostFetchPending { blocked }) => {
                observer.dirty_fetch_updated(FetchState::Uncertain);
                let record = make_record(
                    PendingState::Captured,
                    true,
                    FetchState::Uncertain,
                    blocked,
                    true,
                );
                observer.pending_updated(&record)?;
                return Err(RuntimeError::PostFetchUncertain {
                    detail: "injected retained-capture failure".into(),
                });
            }
            Some(LiveInjection::LandFailed) => {
                observer.dirty_fetch_updated(dirty_fetch);
                let mut record = make_record(PendingState::Lost, false, dirty_fetch, false, false);
                record.detail = Some("injected land failure".into());
                observer.pending_updated(&record)?;
                return Err(RuntimeError::LandFailed {
                    store_consistent: StoreConsistent,
                });
            }
            Some(LiveInjection::PublishConflict) => {
                observer.dirty_fetch_updated(dirty_fetch);
                let captured = make_record(PendingState::Captured, true, dirty_fetch, false, true);
                observer.pending_updated(&captured)?;
                let resumed = make_record(PendingState::Captured, false, dirty_fetch, false, true);
                observer.pending_updated(&resumed)?;
                let landed = make_record(PendingState::Landed, false, dirty_fetch, false, false);
                observer.pending_updated(&landed)?;
                return Err(RuntimeError::PublishConflict {
                    expected_old,
                    current: None,
                });
            }
            None => {}
        }
        observer.dirty_fetch_updated(dirty_fetch);
        let captured = make_record(PendingState::Captured, true, dirty_fetch, false, true);
        observer.pending_updated(&captured)?;
        let resumed = make_record(PendingState::Captured, false, dirty_fetch, false, true);
        observer.pending_updated(&resumed)?;
        let landed = make_record(PendingState::Landed, false, dirty_fetch, false, false);
        observer.pending_updated(&landed)?;
        if let Some(gate) = lock(&self.state).live_after_observer_gate.take() {
            gate.enter_and_wait();
        }
        let compat = test_live_compat(bc.config);
        let commit = object_hash(b"test-live-commit", seed.as_bytes());
        let published = PublishedCheckpoint {
            commit,
            tree,
            manifest: Some(manifest),
            manifest_depth: Some(depth),
            runtime_snapshot_ref: Some(manifest),
            runtime_compat: Some(compat.clone()),
        };
        let processes = {
            let mut state = lock(&self.state);
            state
                .checkpoints
                .entry(key.clone())
                .or_default()
                .push(published);
            state.heads.insert(key, commit);
            state.processes.clone()
        };
        Ok(BackendLiveCheckpointOutcome {
            commit,
            tree_root: tree,
            manifest,
            manifest_depth: depth,
            runtime_compat: compat,
            timings: CheckpointTimings {
                pause_us: 1,
                prepare_fs_us: 1,
                dirty_fetch_us: 1,
                prefault_us: 1,
                capture_us: 1,
                resume_us: 1,
                land_us: 1,
                publish_us: 1,
                total_us: 1,
                ..CheckpointTimings::default()
            },
            lineage_advanced: true,
            processes,
        })
    }

    fn land_pending(
        &self,
        call: &BackendCall<'_>,
        pending: &PendingCheckpointRecord,
        force: bool,
        observer: &mut dyn LiveTransactionObserver,
    ) -> Result<BackendLiveCheckpointOutcome, RuntimeError> {
        self.enter_full(
            CallKind::Land,
            call,
            Some(pending.expected_old.unwrap_or(pending.manifest)),
            Some(pending.manifest),
            force,
        )?;
        let injection = lock(&self.state).land_injection.take();
        match injection {
            Some(LandInjection::PublishConflict) => {
                let mut record = pending.clone();
                record.state = PendingState::Landed;
                record.capture_retained = false;
                record.vm_paused = false;
                record.vm_resumed = true;
                record.guest_released = true;
                observer.pending_updated(&record)?;
                return Err(RuntimeError::PublishConflict {
                    expected_old: pending.expected_old,
                    current: None,
                });
            }
            Some(LandInjection::LandFailed) => {
                let mut record = pending.clone();
                record.state = PendingState::Lost;
                record.capture_retained = false;
                record.vm_paused = false;
                record.vm_resumed = true;
                record.guest_released = true;
                record.detail = Some("injected land failure".into());
                observer.pending_updated(&record)?;
                return Err(RuntimeError::LandFailed {
                    store_consistent: StoreConsistent,
                });
            }
            None => {}
        }
        let mut record = pending.clone();
        record.state = PendingState::Landed;
        record.capture_retained = false;
        record.vm_paused = false;
        record.vm_resumed = true;
        record.guest_released = true;
        record.resumed_at_ns = record.resumed_at_ns.or(Some(1));
        observer.pending_updated(&record)?;
        let compat = test_live_compat(call.config);
        let seed = format!(
            "land:{}:{}:{}",
            call.op_id,
            hash_to_hex(&pending.manifest),
            pending.manifest_depth
        );
        let commit = object_hash(b"test-live-commit", seed.as_bytes());
        let published = PublishedCheckpoint {
            commit,
            tree: pending.tree,
            manifest: Some(pending.manifest),
            manifest_depth: Some(pending.manifest_depth),
            runtime_snapshot_ref: Some(pending.manifest),
            runtime_compat: Some(compat.clone()),
        };
        let key = Self::key(call);
        let processes = {
            let mut state = lock(&self.state);
            state
                .checkpoints
                .entry(key.clone())
                .or_default()
                .push(published);
            state.heads.insert(key, commit);
            state.processes.clone()
        };
        Ok(BackendLiveCheckpointOutcome {
            commit,
            tree_root: pending.tree,
            manifest: pending.manifest,
            manifest_depth: pending.manifest_depth,
            runtime_compat: compat,
            timings: CheckpointTimings {
                land_us: 1,
                publish_us: 1,
                total_us: 2,
                ..CheckpointTimings::default()
            },
            lineage_advanced: true,
            processes,
        })
    }

    fn restore(
        &self,
        call: &BackendCall<'_>,
        target: &CheckpointRef,
    ) -> Result<BackendRestoreOutcome, RuntimeError> {
        self.enter_full(
            CallKind::Restore,
            call,
            Some(target.commit),
            target.manifest,
            false,
        )?;
        if let Some(error) = lock(&self.state).restore_failure.take() {
            return Err(error);
        }
        let key = Self::key(call);
        let (depth, processes) = {
            let mut state = lock(&self.state);
            let depth = state
                .checkpoints
                .get(&key)
                .and_then(|list| {
                    list.iter()
                        .find(|checkpoint| checkpoint.commit == target.commit)
                        .and_then(|checkpoint| checkpoint.manifest_depth)
                })
                .unwrap_or(0);
            state.heads.insert(key, target.commit);
            (depth, state.processes.clone())
        };
        let resume_token = ResumeToken::new(format!("resume-{}", call.op_id)).map_err(|error| {
            RuntimeError::InvalidRequest {
                reason: error.to_string(),
            }
        })?;
        Ok(BackendRestoreOutcome {
            generation: call.handle.generation,
            resume_token,
            timings: RecoveryTimings {
                stop_us: 1,
                serve_us: 1,
                fs_us: 1,
                load_us: 1,
                resume_us: 1,
                total_us: 5,
                ..RecoveryTimings::default()
            },
            manifest_depth: depth,
            processes,
        })
    }

    fn fork(
        &self,
        call: &BackendCall<'_>,
        parent: &CheckpointRef,
        children: &[ForkChildCall],
    ) -> Result<BackendForkOutcome, RuntimeError> {
        self.enter(CallKind::Fork, call, None)?;
        let state = lock(&self.state);
        let manifest = parent
            .manifest
            .ok_or_else(|| RuntimeError::InvalidRequest {
                reason: "fork test backend requires a parent manifest".into(),
            })?;
        let mut outcomes = Vec::with_capacity(children.len());
        for (index, child) in children.iter().enumerate() {
            let configured = state
                .fork_children
                .as_ref()
                .and_then(|list| list.get(index))
                .cloned();
            let outcome = match configured {
                Some(outcome) => outcome,
                None => agentvfs::sandbox_runtime::ChildForkOutcome::Loaded {
                    resume_token: ResumeToken::new(format!("resume-test-fork-{index}"))
                        .expect("token"),
                },
            };
            let processes = match &outcome {
                agentvfs::sandbox_runtime::ChildForkOutcome::Loaded { .. } => {
                    state.processes.clone()
                }
                agentvfs::sandbox_runtime::ChildForkOutcome::Failed { .. } => Vec::new(),
            };
            outcomes.push(BackendForkChildOutcome {
                handle: child.handle.clone(),
                outcome,
                load_us: 10,
                timings: ForkChildTimings {
                    vmstate_us: 1,
                    fc_prepare_us: 2,
                    nydusd_us: 3,
                    snapshot_load_us: 2,
                    repin_us: 1,
                    resume_us: 1,
                    total_us: 10,
                    ..ForkChildTimings::default()
                },
                processes,
            });
        }
        let family_serve =
            if call.config.fork_serve == agentvfs::sandbox_runtime::ForkServeMode::Family {
                Some(agentvfs::sandbox_runtime::FamilyServeIdentity {
                    serve_id: format!("family-test-{}", call.op_id.as_str()),
                    manifest,
                })
            } else {
                None
            };
        Ok(BackendForkOutcome {
            children: outcomes,
            family_serve,
            parent_tree: object_hash(b"test-tree", call.op_id.as_str().as_bytes()),
            manifest_depth: 0,
            runtime_compat: test_live_compat(call.config),
            timings_us: 42,
            timings: ForkTimings {
                validate_us: 1,
                pins_us: 2,
                family_us: 3,
                stop_precreated_us: 4,
                load_us: 5,
                seed_wait_us: 7,
                seed_build_us: 8,
                total_us: 42,
            },
            parent_processes: state.processes.clone(),
        })
    }

    fn recover(
        &self,
        call: &BackendCall<'_>,
        pending: Option<&PendingCheckpointRecord>,
    ) -> Result<BackendRecoverOutcome, RuntimeError> {
        self.enter(CallKind::Recover, call, None)?;
        let key = Self::key(call);
        let state = lock(&self.state);
        let processes = state.processes.clone();
        let pending_artifact = pending.map(|record| {
            if let Some(override_state) = state.pending_artifact_override {
                return override_state;
            }
            match record.state {
                PendingState::Lost | PendingState::Invalidated => PendingArtifactState::Lost,
                _ => PendingArtifactState::MissingArtifact,
            }
        });
        if let Some(cas) = &state.cas_override {
            return Ok(BackendRecoverOutcome {
                cas: cas.clone(),
                processes,
                pending_artifact,
                recovered_state: None,
            });
        }
        Ok(BackendRecoverOutcome {
            cas: CasTruth {
                branch: call.config.branch.clone(),
                head: state.heads.get(&key).copied(),
                published: state.checkpoints.get(&key).cloned().unwrap_or_default(),
                durable_manifests: Vec::new(),
            },
            processes,
            pending_artifact,
            recovered_state: None,
        })
    }
}

pub fn test_live_compat(config: &RuntimeConfigV1) -> RuntimeCompat {
    let mem_bytes = config
        .firecracker
        .as_ref()
        .map(|fc| fc.mem_size_mib * 1024 * 1024)
        .unwrap_or(4096);
    RuntimeCompat::new(
        "firecracker",
        "Firecracker test",
        mem_bytes,
        1,
        "{\"arch\":\"x86_64\",\"config\":{\"mem_size_mib\":512,\"vcpu_count\":1}}",
    )
}

pub fn mock_checkpoint_commit(sandbox_id: &str, generation: u64, counter: u64) -> Hash {
    let seed = format!("{sandbox_id}:{generation}:{counter}");
    object_hash(b"test-commit", seed.as_bytes())
}

pub fn find_process_state_files(state_dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(state_dir).expect("read state dir") {
        let entry = entry.expect("entry");
        if entry.file_type().unwrap().is_dir() {
            let candidate = entry.path().join("process-state.json");
            if candidate.exists() {
                files.push(candidate);
            }
        }
    }
    files.sort();
    files
}

pub fn find_single_process_state_file(state_dir: &Path) -> PathBuf {
    let files = find_process_state_files(state_dir);
    assert_eq!(files.len(), 1, "expected one sandbox state file: {files:?}");
    files.into_iter().next().unwrap()
}

pub fn ops_files_for_state_file(state_file: &Path) -> Vec<PathBuf> {
    let ops_dir = state_file.parent().unwrap().join("ops");
    let mut files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&ops_dir) {
        for entry in entries {
            let entry = entry.expect("ops entry");
            if entry.file_type().unwrap().is_file() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.starts_with('.') {
                    files.push(entry.path());
                }
            }
        }
    }
    files.sort();
    files
}

pub fn dir_non_hidden_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries {
            let entry = entry.expect("entry");
            if entry.file_type().unwrap().is_file() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.starts_with('.') {
                    total += entry.metadata().expect("metadata").len();
                }
            }
        }
    }
    total
}

/// Make the next M19 state writes fail by replacing the state file with a
/// directory; returns the backup path holding the previous state file.
pub fn block_state_writes(state_file: &Path) -> PathBuf {
    let backup = state_file.with_file_name("process-state.json.bak");
    std::fs::rename(state_file, &backup).expect("backup state file");
    std::fs::create_dir(state_file).expect("create blocking directory");
    backup
}

pub fn restore_state_writes(state_file: &Path, backup: &Path) {
    let metadata = std::fs::metadata(state_file).expect("blocked state path");
    if metadata.is_dir() {
        std::fs::remove_dir(state_file).expect("remove blocking directory");
    }
    std::fs::rename(backup, state_file).expect("restore state file");
}
