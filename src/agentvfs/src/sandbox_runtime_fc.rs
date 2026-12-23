//! Real Firecracker backend for the Sandbox Runtime: Phase 1 `fs_only`,
//! Phase 2 single-sandbox live-deferred root/Diff/land/restore/rollback
//! transactions, and Phase 3 forked children over family or per-child
//! `memsnap serve`, layered parent memory/FS stores, the pure pre-boot FC
//! warm pool, and layered cold recovery.
//!
//! This module implements [`SandboxBackend`] over real Pando components:
//! vendored `nydusd` (virtiofs + AgentVfs control verbs), Firecracker
//! (`fs_only` boot, live pause/state-only snapshot, snapshot load with UFFD)
//! and `memsnap`/`memserve_fc` (live deferred split/land, dual-UFFD lazy
//! serve, family serve and layered parent sources). It reuses the process
//! foundation (`sandbox_runtime_process`) for process specs, pidfd/start-time
//! identities, synchronous reaping, stop/kill escalation, short-socket
//! helpers and the rebuildable process-state cache; no per-sandbox
//! supervisor thread, async runtime, or second store writer is introduced.
//!
//! All lifecycle operations are synchronous and serialized per sandbox by
//! the service's operation lock; the backend keeps only rebuildable
//! in-memory handles (one [`ProcessSupervisor`] per sandbox so different
//! sandboxes never share a blocking lock) plus the retained deferred capture
//! required for same-artifact retry, the shared family-serve owner and the
//! per-sandbox pure-FC warm pools. Committed truth is always CAS:
//! `fs_only` checkpoints ask the mounted `AgentVfs` verb to flush+commit,
//! live checkpoints sequence pause → state-only snapshot → `runtime/prepare`
//! → guarded live capture → dirty settle/prefault → resume → deferred land
//! → `runtime/publish`; rollbacks move the branch ref through the nydusd
//! `rollback` verb to the exact publish commit; restores stop/reap the old
//! generation, pin the exact commit and load the Firecracker snapshot with
//! dual UFFD before resuming; forks validate a landed root/Diff checkpoint
//! over the layered chain, bind all child UFFD pairs before load, load
//! children in bounded parallel with per-child failure isolation, and leave
//! the parent running; recovery rebuilds [`CasTruth`] from layered read-only
//! store opens (never taking `writer.lock`) and reaps orphan processes.
//!
//! Guest control runs over Firecracker's serial stdin/stdout:
//!
//! - host → guest (serial FIFO lines): `DRAIN <seq>` and
//!   `GO <seq> - lin:inplace<seq>`; a fork returns with the child guest at
//!   its checkpoint quiesce wait and the Runtime guest controller writes the
//!   release GO line;
//! - guest → host (`guest.log` lines): `FC1_GUEST_READY` at boot,
//!   `RBDRAIN_SYNCED seq=<seq> ...` after `sync`, `GO_ACK seq=<seq>` after
//!   accepting GO, and `RBDRAIN_WATCHDOG fired=1` if the GO never arrives.
//!
//! The `fs_only` in-place rollback is a drained swap: the host waits for the
//! seq-tagged drain ack, issues the nydusd rollback verb to the target
//! commit, verifies the mounted branch/commit, writes GO, and waits for the
//! GO ack without a watchdog firing.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::commit::{RuntimeCompat, COMMIT_TAG};
use crate::cow::{CowChildExport, CowTemplate, COW_LOWER_FD};
use crate::hash::{hash_to_hex, hex_to_hash_strict, Hash};
use crate::memserve;
use crate::memsnap::{ManifestHead, MTAIL_TAG};
use crate::object_store::ObjectStore;
use crate::pack_store::{create_store_pin, MemStore, PINS_DIR, PINS_LOCK_FILE, WRITER_LOCK_FILE};
use crate::sandbox_runtime::sandbox_runtime_service::{
    BackendCall, BackendCheckpointOutcome, BackendCreateOutcome, BackendForkChildOutcome,
    BackendForkOutcome, BackendLiveCheckpointOutcome, BackendRecoverOutcome, BackendRestoreOutcome,
    BackendRollbackOutcome, BackendStartOutcome, BackendStatusOutcome, BackendStopOutcome,
    CheckpointMemoryBase, ForkChildCall, LiveCheckpointCall, LiveTransactionObserver,
    SandboxBackend, SandboxPaths,
};
use crate::sandbox_runtime::{
    CaptureMode, CapturedArtifactRef, CasTruth, CheckpointRef, CheckpointTimings, ChildForkOutcome,
    CleanupContext, CleanupPolicy, DerivedSockets, DirtyMode, FamilyServeIdentity,
    FcProcessIdentity, FetchState, ForkChildTimings, ForkServeMode, ForkTimings, LifecycleTimings,
    OperationId, PendingArtifactState, PendingCheckpointRecord, PendingManifestShape,
    PendingQuiesce, PendingQuiesceKind, PendingState, PrefaultMode, PublishedCheckpoint,
    RecoveryTimings, ResumeToken, RuntimeConfigV1, RuntimeError, SandboxHandle, SandboxState,
    StoreConsistent, DEFAULT_FLATTEN_EVERY, MAX_PARENT_CHAIN_DEPTH, MAX_UNIX_SOCKET_PATH_BYTES,
    NYDUSD_VHOST_SOCKET_NAME,
};
use crate::sandbox_runtime_capture::{
    apply_prefault_outcome, capture_diff_live, capture_diff_live_cow, capture_root_live,
    fetch_guest_dirty_log, monotonic_now_ns, run_prefault_plan_with_clean_proof,
    validate_landed_manifest_layered, CaptureError, CaptureTimeouts, CapturedArtifactMeta,
    DeferredLiveCapture, DiffCaptureRequest, DiffManifestShape, DirtyUnionLog, ManifestExpectation,
    ManifestShape, PrefaultOptions, PrefaultRequest, ResumeGate, RootCaptureError,
    VerifiedRootCapture, MAX_VMSTATE_BYTES,
};
use crate::sandbox_runtime_family::{
    plan_fork_family, validate_landed_fork_checkpoint_layered, ChildSocketPair, FamilyServeConfig,
    FamilyServeSpawnFailure, ForkFamilyPlan, ForkFamilyRequest, ForkTemplate, LandedForkCheckpoint,
    MemsnapFamilyServe, FAMILY_SERVE_LOG_FILE,
};
use crate::sandbox_runtime_pool::{
    ClaimedFcSlot, FcWarmPool, WarmPoolConfig, WarmPoolError, WarmPoolShape, MAX_WARM_POOL_CAPACITY,
};
use crate::sandbox_runtime_process::{
    clear_stale_socket, observe_process, probe_unix_socket, process_identity, validate_socket_path,
    ProcessError, ProcessHandle, ProcessIdentity, ProcessObservation, ProcessRecord, ProcessSpec,
    ProcessStateRecord, ProcessStateStatus, ProcessStateStore, ProcessSupervisor, ReadyPolicy,
    SocketProbe, StdioSpec, StopPolicy, SEED_SERVE_PROCESS_KEY,
};

/// Rendered nydusd config file name inside the sandbox directory.
pub const NYDUSD_CONFIG_FILE: &str = "nydusd-cfg.json";
/// nydusd structured log file name inside the sandbox directory.
pub const NYDUSD_LOG_FILE: &str = "nydusd.log";
/// nydusd stderr capture file name inside the sandbox directory.
pub const NYDUSD_STDERR_LOG_FILE: &str = "nydusd.stderr.log";
/// Firecracker stderr capture file name inside the sandbox directory.
pub const FIRECRACKER_LOG_FILE: &str = "fc.log";
/// Firecracker guest serial log file name inside the sandbox directory.
pub const GUEST_LOG_FILE: &str = "guest.log";
/// Guest serial command FIFO name inside the sandbox directory.
pub const GUEST_FIFO_FILE: &str = "fifo";

/// Guest boot marker printed after mounting the `agentvfs` virtiofs tag.
pub const GUEST_READY_MARKER: &str = "FC1_GUEST_READY";
/// Guest pong marker for the `PING` command.
pub const GUEST_PONG_MARKER: &str = "GUEST_PONG";
/// Guest drain ack marker: `RBDRAIN_SYNCED seq=<seq> n=<n>`.
pub const RBDRAIN_SYNCED_MARKER: &str = "RBDRAIN_SYNCED";
/// Guest watchdog marker when GO never arrives inside the guest's window.
pub const RBDRAIN_WATCHDOG_MARKER: &str = "RBDRAIN_WATCHDOG fired=1";
/// Guest GO ack marker: `GO_ACK seq=<seq> ...`.
pub const GUEST_GO_ACK_MARKER: &str = "GO_ACK";
/// Guest GO rejection marker: `GO_BAD seq=<seq> ...`.
pub const GUEST_GO_BAD_MARKER: &str = "GO_BAD";

/// Dual-UFFD serve front socket (Firecracker `mem_backend.backend_path`).
pub const SERVE_FRONT_SOCKET_NAME: &str = "srv.sock";
/// Dual-UFFD serve backend socket (nydusd `AGENTVFS_MEMSERVE_SOCK`).
pub const SERVE_BACKEND_SOCKET_NAME: &str = "srvb.sock";
/// memsnap serve log file inside the sandbox directory.
pub const MEMSNAP_SERVE_LOG_FILE: &str = "serve.log";
/// Environment variable selecting the memsnap binary (existing gate
/// convention; resolved per checkpoint/restore without polluting child env).
pub const MEMSNAP_BINARY_ENV: &str = "AGENTVFS_MEMSNAP_BIN";
/// Per-sandbox restore-only environment handed to nydusd for cooperative
/// UFFD registration on `SET_MEM_TABLE`.
pub const MEMSERVE_SOCK_ENV: &str = "AGENTVFS_MEMSERVE_SOCK";
pub const COW_AGENT_SOCK_ENV: &str = "AGENTVFS_COW_AGENT_SOCK";
pub const COW_BACKEND_SOCK_ENV: &str = "AGENTVFS_COW_BACKEND_SOCK";
const BYTES_PER_MIB: u64 = 1024 * 1024;
const PAGE_BYTES: u64 = 4096;
const MAX_FORK_LOAD_THREADS: usize = 8;

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn invalid(reason: impl Into<String>) -> RuntimeError {
    RuntimeError::InvalidRequest {
        reason: reason.into(),
    }
}

fn config_error(error: impl std::fmt::Display) -> RuntimeError {
    invalid(error.to_string())
}

fn state_io(path: &Path, action: &str, error: impl std::fmt::Display) -> RuntimeError {
    RuntimeError::from(ProcessError::StateIo {
        path: path.display().to_string(),
        reason: format!("{action}: {error}"),
    })
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn elapsed_us(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX)
}

// ---------------------------------------------------------------------------
// Layered store readers, target pins and child pin cleanup
// ---------------------------------------------------------------------------

fn config_parent_store_layers(config: &RuntimeConfigV1, explicit: &[PathBuf]) -> Vec<PathBuf> {
    if explicit.is_empty() {
        config.parent_store.clone().into_iter().collect()
    } else {
        explicit.to_vec()
    }
}

fn open_object_store_read_only_layered(
    store: &Path,
    parent_layers: &[PathBuf],
) -> Result<ObjectStore, RuntimeError> {
    let mut seen = BTreeSet::new();
    for parent in parent_layers {
        if parent == store || !seen.insert(parent.as_path()) {
            return Err(invalid(format!(
                "parent store layer {} duplicates the primary store or another layer",
                parent.display()
            )));
        }
    }
    if parent_layers.is_empty() {
        return ObjectStore::new_pack_read_only(store).map_err(|error| {
            invalid(format!("open store read-only {}: {error}", store.display()))
        });
    }
    let deepest = parent_layers.last().expect("non-empty parent layers");
    let mut parent = ObjectStore::new_pack_read_only(deepest).map_err(|error| {
        invalid(format!(
            "open parent store layer read-only {}: {error}",
            deepest.display()
        ))
    })?;
    for layer in parent_layers[..parent_layers.len() - 1].iter().rev() {
        parent = ObjectStore::new_pack_layered_read_only(layer, parent).map_err(|error| {
            invalid(format!(
                "open parent store layer read-only {}: {error}",
                layer.display()
            ))
        })?;
    }
    ObjectStore::new_pack_layered_read_only(store, parent).map_err(|error| {
        invalid(format!(
            "open layered store read-only {}: {error}",
            store.display()
        ))
    })
}

fn open_memory_layers_read_only_cfg(
    store: &Path,
    parent_layers: &[PathBuf],
) -> Result<Vec<MemStore>, RuntimeError> {
    let canonical = |path: &Path| -> Result<PathBuf, RuntimeError> {
        match fs::canonicalize(path) {
            Ok(resolved) => Ok(resolved),
            Err(error) if error.kind() == io::ErrorKind::NotFound => std::path::absolute(path)
                .map_err(|error| {
                    invalid(format!("resolve memory layer {}: {error}", path.display()))
                }),
            Err(error) => Err(invalid(format!(
                "resolve memory layer {}: {error}",
                path.display()
            ))),
        }
    };
    let primary_key = canonical(store)?;
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    seen.insert(primary_key);
    for (index, parent) in parent_layers.iter().enumerate() {
        let key = canonical(parent)?;
        if !seen.insert(key) {
            return Err(invalid(format!(
                "memory parent layer {index} '{}' duplicates the primary store or another layer",
                parent.display()
            )));
        }
    }
    let mut layers = Vec::with_capacity(1 + parent_layers.len());
    for layer in std::iter::once(store.to_path_buf()).chain(parent_layers.iter().cloned()) {
        if !layer.join("version").is_file() {
            return Err(invalid(format!(
                "open memory store {}: layer {} is not initialized (missing version)",
                store.display(),
                layer.display()
            )));
        }
        if !layer.join(crate::pack_store::MEM_PACK_FILE).is_file() {
            // A fork child's store has no memory half until its first land
            // (nydusd initializes only the FS pack layout); reads fall
            // through to the remaining read-only parent layers.
            continue;
        }
        layers.push(MemStore::open_read_only(&layer).map_err(|error| {
            invalid(format!(
                "open memory store {} (layer {}): {error}",
                store.display(),
                layer.display()
            ))
        })?);
    }
    if layers.is_empty() {
        return Err(invalid(format!(
            "open memory store {}: no layer in the chain has a {}",
            store.display(),
            crate::pack_store::MEM_PACK_FILE
        )));
    }
    Ok(layers)
}

fn layered_manifest_head(
    layers: &[MemStore],
    manifest: &Hash,
) -> Result<ManifestHead, RuntimeError> {
    memserve::manifest_head_layered(&layers[0], &layers[1..], manifest)
        .map_err(|error| invalid(format!("manifest head {}: {error}", hash_to_hex(manifest))))
}

fn layered_verify_closure(layers: &[MemStore], manifests: &[Hash]) -> Result<usize, RuntimeError> {
    let reader = memserve::layered_memory_reader(&layers[0], &layers[1..])
        .map_err(|error| invalid(format!("memory closure layers: {error}")))?;
    crate::memsnap::verify_memory_closure(&reader, manifests)
        .map_err(|error| invalid(format!("memory closure: {error}")))
}

static TARGET_PIN_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Short-lived GC-exclusion pins protecting an in-flight rollback target
/// closure on every store layer that holds objects in it. Restore/fork use
/// the child-lifetime [`LifetimeTargetPins`] instead. Files are removed
/// under the shared `pins.lock` on drop; the flock is held until drop.
struct LayeredTargetPins {
    paths: Vec<PathBuf>,
    _files: Vec<File>,
}

impl LayeredTargetPins {
    fn acquire(
        store_root: &Path,
        parent_layers: &[PathBuf],
        label: &str,
        roots: &[Hash],
    ) -> Result<Self, RuntimeError> {
        let id = format!(
            "runtime-{label}-{}-{}",
            std::process::id(),
            TARGET_PIN_COUNTER.fetch_add(1, Ordering::SeqCst)
        );
        let mut paths = Vec::new();
        let mut files = Vec::new();
        for layer in std::iter::once(store_root.to_path_buf()).chain(parent_layers.iter().cloned())
        {
            if !layer.join("version").is_file() {
                continue;
            }
            let store = ObjectStore::new_pack_read_only(&layer).map_err(|error| {
                invalid(format!(
                    "open store layer {} for target pin: {error}",
                    layer.display()
                ))
            })?;
            let mut pin_roots: Vec<Hash> = store
                .list_refs()
                .map_err(|error| {
                    invalid(format!(
                        "list refs of store layer {} for target pin: {error}",
                        layer.display()
                    ))
                })?
                .into_iter()
                .map(|(_, head)| head)
                .collect();
            for root in roots {
                if !pin_roots.contains(root) && store.object_exists(root) {
                    pin_roots.push(*root);
                }
            }
            if pin_roots.is_empty() {
                continue;
            }
            let file = create_store_pin(&layer, &id, &pin_roots).map_err(|error| {
                invalid(format!(
                    "create target pin {id} in {}: {error}",
                    layer.display()
                ))
            })?;
            paths.push(layer.join(PINS_DIR).join(&id));
            files.push(file);
        }
        Ok(Self {
            paths,
            _files: files,
        })
    }
}

impl Drop for LayeredTargetPins {
    fn drop(&mut self) {
        for path in &self.paths {
            let result = (|| -> io::Result<()> {
                let dir = path.parent().unwrap_or_else(|| Path::new("/"));
                let lock = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(dir.join(PINS_LOCK_FILE))?;
                lock.lock_shared()?;
                match fs::remove_file(path) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(error),
                }
            })();
            if let Err(error) = result {
                eprintln!(
                    "agentvfs: failed to remove runtime target pin '{}': {error}; stale roots remain protected",
                    path.display()
                );
            }
        }
    }
}

const TARGET_PIN_OWNER_DIR: &str = "target-pins";
const TARGET_PIN_OWNER_FORMAT: u32 = 1;

fn valid_target_pin_id(id: &str) -> bool {
    id.starts_with("runtime-")
        && id.len() > "runtime-".len()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn finalized_target_pin_owner_stem(name: &str) -> Option<&str> {
    let stem = name.strip_suffix(".json")?;
    valid_target_pin_id(stem).then_some(stem)
}

fn incomplete_target_pin_owner_temp(name: &str) -> bool {
    let Some((stem, pid)) = name.rsplit_once(".tmp.") else {
        return false;
    };
    valid_target_pin_id(stem)
        && !pid.is_empty()
        && pid.chars().all(|c| c.is_ascii_digit())
        && pid.parse::<u32>().is_ok()
}

fn target_pin_owner_temp_path(owner_path: &Path, pid: u32) -> PathBuf {
    owner_path.with_extension(format!("tmp.{pid}"))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TargetPinOwnerRecord {
    format: u32,
    id: String,
    pin_paths: Vec<PathBuf>,
    target_commit: String,
    target_manifest: String,
    layers: Vec<PathBuf>,
}

/// Collect the target checkpoint's complete FS-object closure across the
/// nearest-first layered store: every commit in the target commit ancestry
/// plus every commit tree. These are the objects a GC mark walk needs as
/// explicit roots on each layer that holds them.
fn collect_target_closure_roots(
    store_root: &Path,
    parent_layers: &[PathBuf],
    target_commit: Hash,
) -> Result<Vec<Hash>, RuntimeError> {
    let objects = open_object_store_read_only_layered(store_root, parent_layers)?;
    let mut stack = vec![target_commit];
    let mut seen: BTreeSet<Hash> = BTreeSet::new();
    let mut roots: Vec<Hash> = Vec::new();
    while let Some(hash) = stack.pop() {
        if !seen.insert(hash) {
            continue;
        }
        if seen.len() > 8192 {
            return Err(invalid(
                "target checkpoint commit ancestry exceeds 8192 commits",
            ));
        }
        let tag = objects.object_tag(&hash).map_err(|error| {
            invalid(format!(
                "read target closure object {}: {error}",
                hash_to_hex(&hash)
            ))
        })?;
        if tag.as_slice() == COMMIT_TAG {
            let commit = objects.read_commit(&hash).map_err(|error| {
                invalid(format!(
                    "read target closure commit {}: {error}",
                    hash_to_hex(&hash)
                ))
            })?;
            roots.push(hash);
            roots.push(commit.tree);
            stack.push(commit.tree);
            stack.extend(commit.parents);
        } else if tag.as_slice() == b"tree" {
            roots.push(hash);
        } else {
            return Err(invalid(format!(
                "target closure root {} has unexpected tag {:?}",
                hash_to_hex(&hash),
                String::from_utf8_lossy(&tag)
            )));
        }
    }
    Ok(roots)
}

/// Exact-target closure pins held for a child/restore runtime's whole
/// lifetime. Pin files are created on every layer that holds a closure
/// object and stay live-locked until the owning runtime or shared family
/// serve is confirmed dead and the pins are explicitly released. The
/// ownership sidecar is written before the pin files are created; crash
/// leaves stale unlock-protected pins cleanable from the recorded
/// ownership after the processes are confirmed dead. Incomplete atomic
/// owner temp files (`<id>.tmp.<pid>`) are recognized and cleaned separately
/// from finalized `<id>.json` records.
struct LifetimeTargetPins {
    paths: Vec<PathBuf>,
    files: Vec<File>,
    owner_path: PathBuf,
}

impl LifetimeTargetPins {
    fn acquire(
        config: &RuntimeConfigV1,
        parent_layers: &[PathBuf],
        label: &str,
        target_commit: Hash,
        target_manifest: Hash,
    ) -> Result<Self, RuntimeError> {
        let closure = collect_target_closure_roots(&config.store, parent_layers, target_commit)?;
        let id = format!(
            "runtime-{label}-{}-{}",
            std::process::id(),
            TARGET_PIN_COUNTER.fetch_add(1, Ordering::SeqCst)
        );
        let mut planned: Vec<(PathBuf, Vec<Hash>)> = Vec::new();
        for layer in std::iter::once(config.store.clone()).chain(parent_layers.iter().cloned()) {
            if !layer.join("version").is_file() {
                return Err(invalid(format!(
                    "target pin layer {} is not initialized (missing version)",
                    layer.display()
                )));
            }
            let store = ObjectStore::new_pack_read_only(&layer).map_err(|error| {
                invalid(format!(
                    "open store layer {} for target pin: {error}",
                    layer.display()
                ))
            })?;
            let mut roots: Vec<Hash> = Vec::new();
            for hash in &closure {
                if roots.contains(hash) {
                    continue;
                }
                if store.object_exists(hash) {
                    roots.push(*hash);
                }
            }
            if roots.is_empty() {
                continue;
            }
            planned.push((layer, roots));
        }
        if planned.is_empty() {
            return Err(invalid(format!(
                "target checkpoint commit {} has no closure objects on any store layer",
                hash_to_hex(&target_commit)
            )));
        }
        let owner_dir = config.sandbox_dir.join(TARGET_PIN_OWNER_DIR);
        fs::create_dir_all(&owner_dir)
            .map_err(|error| state_io(&owner_dir, "create target pin owner dir", error))?;
        let owner_path = owner_dir.join(format!("{id}.json"));
        let pin_paths: Vec<PathBuf> = planned
            .iter()
            .map(|(layer, _)| layer.join(PINS_DIR).join(&id))
            .collect();
        let layers: Vec<PathBuf> = planned.iter().map(|(layer, _)| layer.clone()).collect();
        let record = TargetPinOwnerRecord {
            format: TARGET_PIN_OWNER_FORMAT,
            id: id.clone(),
            pin_paths: pin_paths.clone(),
            target_commit: hash_to_hex(&target_commit),
            target_manifest: hash_to_hex(&target_manifest),
            layers,
        };
        let bytes = serde_json::to_vec_pretty(&record)
            .map_err(|error| invalid(format!("serialize target pin owner: {error}")))?;
        let tmp = target_pin_owner_temp_path(&owner_path, std::process::id());
        let write_owner = (|| -> io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp, &owner_path)?;
            Ok(())
        })();
        if let Err(error) = write_owner {
            let _ = fs::remove_file(&tmp);
            let _ = fs::remove_file(&owner_path);
            let _ = fs::remove_dir(&owner_dir);
            return Err(state_io(&owner_path, "write target pin owner", error));
        }
        let mut files: Vec<File> = Vec::new();
        let mut paths: Vec<PathBuf> = Vec::new();
        for (layer, roots) in planned {
            match create_store_pin(&layer, &id, &roots) {
                Ok(file) => {
                    paths.push(layer.join(PINS_DIR).join(&id));
                    files.push(file);
                }
                Err(error) => {
                    drop(files);
                    for path in &paths {
                        remove_pin_file(path);
                    }
                    let _ = fs::remove_file(&owner_path);
                    let _ = fs::remove_dir(&owner_dir);
                    return Err(invalid(format!(
                        "create target pin {id} in {}: {error}",
                        layer.display()
                    )));
                }
            }
        }
        Ok(Self {
            paths,
            files,
            owner_path,
        })
    }

    fn owner_path(&self) -> &Path {
        &self.owner_path
    }

    fn is_intact(&self) -> bool {
        self.owner_path.is_file() && self.paths.iter().all(|path| path.is_file())
    }
}

impl Drop for LifetimeTargetPins {
    fn drop(&mut self) {
        let files = std::mem::take(&mut self.files);
        drop(files);
        for path in &self.paths {
            remove_pin_file(path);
        }
        match fs::remove_file(&self.owner_path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => eprintln!(
                "agentvfs: failed to remove target pin owner '{}': {error}",
                self.owner_path.display()
            ),
        }
        if let Some(dir) = self.owner_path.parent() {
            let _ = fs::remove_dir(dir);
        }
    }
}

/// Remove every recorded target pin ownership sidecar (except explicit
/// exclusions) and its pin files after the owning sandbox processes are
/// confirmed dead. Direct-parent nydusd pins (`c-...`) are never touched;
/// this only removes pins listed in the runtime's recorded ownership files.
fn remove_recorded_target_pins_except(
    config: &RuntimeConfigV1,
    exclude: &[&Path],
) -> Result<(), RuntimeError> {
    let dir = config.sandbox_dir.join(TARGET_PIN_OWNER_DIR);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(state_io(&dir, "scan target pin owners", error)),
    };
    let excluded: Vec<PathBuf> = exclude
        .iter()
        .map(|path| fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
        .collect();
    let mut remaining = 0usize;
    for entry in entries {
        let entry = entry.map_err(|error| state_io(&dir, "read target pin owner entry", error))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if excluded.contains(&canonical) {
            remaining += 1;
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return Err(invalid(format!(
                "unrecognized target pin owner entry {}",
                path.display()
            )));
        };
        if incomplete_target_pin_owner_temp(name) {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(state_io(&path, "remove incomplete target pin owner", error))
                }
            }
            continue;
        }
        let Some(stem) = finalized_target_pin_owner_stem(name) else {
            return Err(invalid(format!(
                "unrecognized target pin owner entry {}",
                path.display()
            )));
        };
        let bytes =
            fs::read(&path).map_err(|error| state_io(&path, "read target pin owner", error))?;
        let record: TargetPinOwnerRecord = serde_json::from_slice(&bytes).map_err(|error| {
            invalid(format!(
                "invalid target pin owner record {}: {error}",
                path.display()
            ))
        })?;
        if record.format != TARGET_PIN_OWNER_FORMAT {
            return Err(invalid(format!(
                "unsupported target pin owner format {} in {}",
                record.format,
                path.display()
            )));
        }
        if record.id != stem {
            return Err(invalid(format!(
                "target pin owner record id {} does not match filename {}",
                record.id,
                path.display()
            )));
        }
        for pin in &record.pin_paths {
            let owned = pin.file_name().and_then(|name| name.to_str()) == Some(record.id.as_str())
                && pin
                    .parent()
                    .and_then(|parent| parent.file_name())
                    .and_then(|name| name.to_str())
                    == Some(PINS_DIR);
            if !owned {
                return Err(invalid(format!(
                    "recorded target pin {} is not owned by {}",
                    pin.display(),
                    record.id
                )));
            }
            remove_pin_file(pin);
        }
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(state_io(&path, "remove target pin owner", error)),
        }
    }
    if remaining == 0 {
        let _ = fs::remove_dir(&dir);
    }
    Ok(())
}

fn child_nydusd_pin_path(parent_store: &Path, child_store: &Path, pid: u32) -> PathBuf {
    let digest = blake3::hash(path_string(child_store).as_bytes()).to_hex();
    parent_store
        .join(PINS_DIR)
        .join(format!("c-{}-{}", &digest.as_str()[..16], pid))
}

fn remove_pin_file(path: &Path) {
    let Some(dir) = path.parent() else {
        return;
    };
    let removed = (|| -> io::Result<()> {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.join(PINS_LOCK_FILE))?;
        lock.lock_shared()?;
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    })();
    if let Err(error) = removed {
        let _ = fs::remove_file(path);
        if error.kind() != io::ErrorKind::NotFound {
            eprintln!(
                "agentvfs: failed to remove child pin '{}': {error}",
                path.display()
            );
        }
    }
}

/// Remove the layered-mount pin a stopped nydusd created in its nearest
/// parent store. Call only after the nydusd identity is confirmed dead.
fn remove_child_nydusd_pin(child_config: &RuntimeConfigV1, pid: u32) {
    if let Some(parent_store) = &child_config.parent_store {
        let path = child_nydusd_pin_path(parent_store, &child_config.store, pid);
        remove_pin_file(&path);
    }
}

fn pool_config_for(
    handle: &SandboxHandle,
    config: &RuntimeConfigV1,
) -> Result<Option<WarmPoolConfig>, RuntimeError> {
    if config.pool.fc_warm == 0 {
        return Ok(None);
    }
    if !config.mem.is_live_deferred() {
        return Err(RuntimeError::NotImplemented {
            feature: "warm pool in fs_only v1 mode (live_deferred only)".into(),
        });
    }
    let capacity = config.pool.fc_warm as usize;
    if capacity > MAX_WARM_POOL_CAPACITY {
        return Err(invalid(format!(
            "pool.fc_warm {capacity} exceeds warm pool capacity {MAX_WARM_POOL_CAPACITY}"
        )));
    }
    let fc = config
        .firecracker
        .as_ref()
        .ok_or_else(|| invalid("warm pool requires firecracker settings"))?;
    WarmPoolShape::from_firecracker(fc)
        .validate()
        .map_err(RuntimeError::from)?;
    let digest =
        blake3::hash(format!("{}:{}", handle.sandbox_id.as_str(), handle.generation).as_bytes())
    .to_hex();
    let pool_id = format!("sb-{}", &digest.as_str()[..16]);
    let root_dir = config.socket_dir.join("pool").join(&pool_id);
    let vhost_probe = root_dir.join("slot-0").join(NYDUSD_VHOST_SOCKET_NAME);
    validate_socket_path(&vhost_probe).map_err(|error| {
        invalid(format!(
            "warm pool slot vhost path {} does not fit the Unix socket bound: {error}",
            vhost_probe.display()
        ))
    })?;
    let cfg = WarmPoolConfig::new(pool_id, root_dir, config.socket_dir.clone(), capacity)
    .with_timeouts(
        config.timeouts.ready_ms,
        20,
        config.kill_escalation.term_grace_ms,
        config.kill_escalation.kill_grace_ms,
    );
    cfg.validate().map_err(RuntimeError::from)?;
    Ok(Some(cfg))
}

// ---------------------------------------------------------------------------
// Config rendering, media paths and process specs
// ---------------------------------------------------------------------------

/// Per-sandbox media/log/FIFO paths derived from `RuntimeConfigV1`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxMediaPaths {
    pub sandbox_dir: PathBuf,
    pub nydusd_config: PathBuf,
    pub nydusd_log: PathBuf,
    pub nydusd_stderr_log: PathBuf,
    pub firecracker_log: PathBuf,
    pub guest_log: PathBuf,
    pub fifo: PathBuf,
}

pub fn sandbox_media_paths(config: &RuntimeConfigV1) -> SandboxMediaPaths {
    let dir = &config.sandbox_dir;
    SandboxMediaPaths {
        sandbox_dir: dir.clone(),
        nydusd_config: dir.join(NYDUSD_CONFIG_FILE),
        nydusd_log: dir.join(NYDUSD_LOG_FILE),
        nydusd_stderr_log: dir.join(NYDUSD_STDERR_LOG_FILE),
        firecracker_log: dir.join(FIRECRACKER_LOG_FILE),
        guest_log: dir.join(GUEST_LOG_FILE),
        fifo: dir.join(GUEST_FIFO_FILE),
    }
}

/// Resolved nydusd source/cache paths: explicit config fields win, otherwise
/// the blobs directory is the bootstrap sibling `blobs/` and the cache work
/// directory is `sandbox_dir/cache`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NydusdSourcePaths {
    pub bootstrap: PathBuf,
    pub blobs_dir: PathBuf,
    pub cache_dir: PathBuf,
}

pub fn resolve_nydusd_sources(config: &RuntimeConfigV1) -> Result<NydusdSourcePaths, RuntimeError> {
    let bootstrap = config
        .bootstrap
        .clone()
        .or_else(|| config.rafs.clone())
        .ok_or_else(|| invalid("nydusd requires rafs or bootstrap path"))?;
    let blobs_dir = match &config.nydusd.blobs_dir {
        Some(dir) => dir.clone(),
        None => bootstrap
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("/"))
            .join("blobs"),
    };
    let cache_dir = config
        .nydusd
        .cache_dir
        .clone()
        .unwrap_or_else(|| config.sandbox_dir.join("cache"));
    Ok(NydusdSourcePaths {
        bootstrap,
        blobs_dir,
        cache_dir,
    })
}

/// Render the nydusd `ConfigV2` + `agentvfs` side-key JSON. No `block`,
/// memserve, prefetch or snapshot fields are emitted; typed `dax_window_mib`
/// enables DAX (`dax: true`) and live_deferred always passes the typed (or
/// derived) `fc_api_sock` for exact DAX dirty ingestion.
pub fn render_nydusd_config(config: &RuntimeConfigV1) -> Result<Value, RuntimeError> {
    render_nydusd_config_with_fc_api(config, None)
}

/// Render the nydusd config with an optional per-generation Firecracker API
/// socket override (used when a pooled preboot FC owns its own API socket).
pub fn render_nydusd_config_with_fc_api(
    config: &RuntimeConfigV1,
    fc_api_override: Option<&Path>,
) -> Result<Value, RuntimeError> {
    render_nydusd_config_with_options(config, fc_api_override, &[])
}

/// Render the nydusd config with an optional Firecracker API socket override
/// and the nearest-first recursive read-only parent layer chain. The direct
/// `config.parent_store` must equal the first chain entry; a multi-layer
/// chain renders `agentvfs.parent_stores` while `parent_store` remains the
/// immediate parent (existing single-parent config JSON is unchanged).
pub fn render_nydusd_config_with_options(
    config: &RuntimeConfigV1,
    fc_api_override: Option<&Path>,
    parent_stores: &[PathBuf],
) -> Result<Value, RuntimeError> {
    config.validate().map_err(config_error)?;
    if !parent_stores.is_empty() {
        for (index, layer) in parent_stores.iter().enumerate() {
            if !layer.is_absolute() {
                return Err(invalid(format!(
                    "parent store layer {index} {} must be absolute",
                    layer.display()
                )));
            }
        }
        if config.parent_store.as_deref() != Some(parent_stores[0].as_path()) {
            return Err(invalid(format!(
                "config.parent_store {:?} must equal the nearest parent_stores entry {}",
                config.parent_store,
                parent_stores[0].display()
            )));
        }
    }
    let sources = resolve_nydusd_sources(config)?;
    let entry_timeout_secs = config.nydusd.entry_timeout_ms as f64 / 1000.0;
    let attr_timeout_secs = config.nydusd.attr_timeout_ms as f64 / 1000.0;
    let mut agentvfs = serde_json::Map::new();
    agentvfs.insert("store".into(), json!(path_string(&config.store)));
    agentvfs.insert("branch".into(), json!(config.branch));
    if let Some(parent_store) = &config.parent_store {
        agentvfs.insert("parent_store".into(), json!(path_string(parent_store)));
    }
    if parent_stores.len() > 1 {
        agentvfs.insert(
            "parent_stores".into(),
            json!(parent_stores
                .iter()
                .map(|layer| path_string(layer))
                .collect::<Vec<_>>()),
        );
    }
    agentvfs.insert("entry_timeout_secs".into(), json!(entry_timeout_secs));
    agentvfs.insert("attr_timeout_secs".into(), json!(attr_timeout_secs));
    if let Some(fc_api_sock) = fc_api_override {
        agentvfs.insert("fc_api_sock".into(), json!(path_string(fc_api_sock)));
    } else if let Some(fc_api_sock) = &config.agentvfs.fc_api_sock {
        agentvfs.insert("fc_api_sock".into(), json!(path_string(fc_api_sock)));
    } else if config.mem.capture == CaptureMode::LiveDeferred {
        let sockets = config
            .derived_sockets()
            .map_err(|error| invalid(error.to_string()))?;
        agentvfs.insert(
            "fc_api_sock".into(),
            json!(path_string(&sockets.firecracker_api)),
        );
    }
    if config.agentvfs.dax_window_mib.is_some() {
        agentvfs.insert("dax".into(), json!(true));
    }
    Ok(json!({
        "version": 2,
        "backend": {
            "type": "localfs",
            "localfs": {"dir": path_string(&sources.blobs_dir)},
        },
        "cache": {
            "type": "blobcache",
            "compressed": false,
            "validate": false,
            "filecache": {"work_dir": path_string(&sources.cache_dir)},
        },
        "rafs": {
            "mode": "direct",
            "validate": false,
            "enable_xattr": true,
        },
        "agentvfs": Value::Object(agentvfs),
    }))
}

/// Render and atomically write the nydusd config (`0600`) to `path`.
pub fn write_nydusd_config(config: &RuntimeConfigV1, path: &Path) -> Result<Value, RuntimeError> {
    write_nydusd_config_with_fc_api(config, path, None)
}

/// Render and atomically write the nydusd config with an optional
/// per-generation Firecracker API socket override.
pub fn write_nydusd_config_with_fc_api(
    config: &RuntimeConfigV1,
    path: &Path,
    fc_api_override: Option<&Path>,
) -> Result<Value, RuntimeError> {
    write_nydusd_config_with_options(config, path, fc_api_override, &[])
}

/// Write the nydusd config with an optional FC API override and recursive
/// nearest-first parent layer chain.
pub fn write_nydusd_config_with_options(
    config: &RuntimeConfigV1,
    path: &Path,
    fc_api_override: Option<&Path>,
    parent_stores: &[PathBuf],
) -> Result<Value, RuntimeError> {
    let rendered = render_nydusd_config_with_options(config, fc_api_override, parent_stores)?;
    let mut bytes = serde_json::to_vec_pretty(&rendered)
        .map_err(|error| invalid(format!("serialize nydusd config: {error}")))?;
    bytes.push(b'\n');
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| state_io(path, "create config parent", error))?;
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(|error| state_io(path, "open nydusd config", error))?;
    file.write_all(&bytes)
        .map_err(|error| state_io(path, "write nydusd config", error))?;
    file.sync_all()
        .map_err(|error| state_io(path, "fsync nydusd config", error))?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    Ok(rendered)
}

/// Derive and validate the short per-sandbox Unix sockets. Every derived
/// leaf (`vhost.sock`, `api.sock`, `fc.sock`) must fit Linux `sun_path`.
pub fn derived_sockets_checked(config: &RuntimeConfigV1) -> Result<DerivedSockets, RuntimeError> {
    let sockets = config.derived_sockets().map_err(config_error)?;
    for path in [
        &sockets.vhost,
        &sockets.nydusd_api,
        &sockets.firecracker_api,
    ] {
        validate_socket_path(path).map_err(RuntimeError::from)?;
    }
    Ok(sockets)
}

/// Build the service's [`SandboxPaths`] from a validated config and slot
/// state directory.
pub fn derive_sandbox_paths(
    config: &RuntimeConfigV1,
    state_dir: &Path,
) -> Result<SandboxPaths, RuntimeError> {
    let sockets = derived_sockets_checked(config)?;
    Ok(SandboxPaths {
        sandbox_dir: config.sandbox_dir.clone(),
        socket_dir: config.socket_dir.clone(),
        state_dir: state_dir.to_path_buf(),
        vhost_socket: sockets.vhost,
        nydusd_api_socket: sockets.nydusd_api,
        firecracker_api_socket: sockets.firecracker_api,
    })
}

/// Build the nydusd [`ProcessSpec`]: `nydusd virtiofs --sock <vhost>
/// --rlimit-nofile 0 --apisock <api> --log-file <log> --config <cfg>
/// --bootstrap <boot> [--request-queues N]`, stdin null, stderr captured to
/// `nydusd.stderr.log`, working directory the sandbox directory. No
/// memserve/UFFD environment variable is set.
pub fn nydusd_process_spec(
    config: &RuntimeConfigV1,
    paths: &SandboxPaths,
) -> Result<ProcessSpec, RuntimeError> {
    let media = sandbox_media_paths(config);
    let sources = resolve_nydusd_sources(config)?;
    validate_socket_path(&paths.vhost_socket).map_err(RuntimeError::from)?;
    validate_socket_path(&paths.nydusd_api_socket).map_err(RuntimeError::from)?;
    let mut spec = ProcessSpec::new(&config.nydusd.binary)
        .arg("virtiofs")
        .arg("--sock")
        .arg(&paths.vhost_socket)
        .arg("--rlimit-nofile")
        .arg("0")
        .arg("--apisock")
        .arg(&paths.nydusd_api_socket)
        .arg("--log-file")
        .arg(&media.nydusd_log)
        .arg("--config")
        .arg(&media.nydusd_config)
        .arg("--bootstrap")
        .arg(&sources.bootstrap)
        .current_dir(&config.sandbox_dir)
        .stdin(StdioSpec::Null)
        .stdout(StdioSpec::Null)
        .stderr(StdioSpec::File(media.nydusd_stderr_log))
        .env_remove(MEMSERVE_SOCK_ENV)
        .env_remove(COW_BACKEND_SOCK_ENV);
    if config.nydusd.request_queues != 1 {
        spec = spec
            .arg("--request-queues")
            .arg(config.nydusd.request_queues.to_string());
    }
    Ok(spec)
}

/// Build the restore nydusd [`ProcessSpec`]: identical argv to
/// [`nydusd_process_spec`] plus per-generation `AGENTVFS_MEMSERVE_SOCK` and
/// `AGENTVFS_RUNTIME_COMMIT` environments. The former registers cooperative
/// UFFD before `SET_LOG_BASE`/`SET_VRING_ENABLE`; the latter makes device-state
/// LOAD land on the exact published commit without a second rollback.
pub fn nydusd_restore_process_spec(
    config: &RuntimeConfigV1,
    paths: &SandboxPaths,
    serve_backend_socket: &Path,
    commit: Hash,
) -> Result<ProcessSpec, RuntimeError> {
    validate_socket_path(serve_backend_socket).map_err(RuntimeError::from)?;
    let mut spec =
        nydusd_process_spec(config, paths)?.env("AGENTVFS_RUNTIME_COMMIT", hash_to_hex(&commit));
    if config.mem.is_cow() {
        spec = spec.env(COW_BACKEND_SOCK_ENV, serve_backend_socket.as_os_str());
    } else {
        spec = spec.env(MEMSERVE_SOCK_ENV, serve_backend_socket.as_os_str());
    }
    Ok(spec)
}

/// Front/backend dual-UFFD serve sockets derived from the short socket dir.
pub fn serve_socket_paths(paths: &SandboxPaths) -> (PathBuf, PathBuf) {
    (
        paths.socket_dir.join(SERVE_FRONT_SOCKET_NAME),
        paths.socket_dir.join(SERVE_BACKEND_SOCKET_NAME),
    )
}

fn serve_log_path(config: &RuntimeConfigV1) -> PathBuf {
    config.sandbox_dir.join(MEMSNAP_SERVE_LOG_FILE)
}

/// Canonical per-manifest Firecracker vmstate path. Naming the vmstate by
/// landed-manifest hash makes restore target discovery deterministic from CAS
/// (`target.manifest`) without a mutable per-checkpoint catalog.
pub fn canonical_vmstate_path(config: &RuntimeConfigV1, manifest: &Hash) -> PathBuf {
    config
        .sandbox_dir
        .join(format!("vmstate-{}.bin", hash_to_hex(manifest)))
}

const QUIESCE_SIDECAR_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GuestQuiesce {
    ParkedGo { seq: u64 },
    Drain { seq: u64 },
}

impl GuestQuiesce {
    fn kind(self) -> &'static str {
        match self {
            GuestQuiesce::ParkedGo { .. } => "parked_go",
            GuestQuiesce::Drain { .. } => "drain",
        }
    }

    fn seq(self) -> u64 {
        match self {
            GuestQuiesce::ParkedGo { seq } | GuestQuiesce::Drain { seq } => seq,
        }
    }

    fn from_kind(kind: &str, seq: u64) -> Result<Self, RuntimeError> {
        match kind {
            "drain" => Ok(GuestQuiesce::Drain { seq }),
            "parked_go" => Ok(GuestQuiesce::ParkedGo { seq }),
            other => Err(invalid(format!(
                "quiesce sidecar has unknown kind {other:?}"
            ))),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct QuiesceSidecar {
    version: u32,
    kind: String,
    seq: u64,
}

fn quiesce_sidecar_path(config: &RuntimeConfigV1, manifest: &Hash) -> PathBuf {
    config
        .sandbox_dir
        .join(format!("vmstate-{}.quiesce.json", hash_to_hex(manifest)))
}

fn write_quiesce_sidecar(
    config: &RuntimeConfigV1,
    manifest: &Hash,
    quiesce: GuestQuiesce,
) -> Result<PathBuf, RuntimeError> {
    let path = quiesce_sidecar_path(config, manifest);
    let sidecar = QuiesceSidecar {
        version: QUIESCE_SIDECAR_VERSION,
        kind: quiesce.kind().to_string(),
        seq: quiesce.seq(),
    };
    let mut bytes = serde_json::to_vec(&sidecar)
        .map_err(|error| invalid(format!("serialize quiesce sidecar: {error}")))?;
    bytes.push(b'\n');
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    fs::write(&tmp, &bytes).map_err(|error| state_io(&tmp, "write quiesce sidecar", error))?;
    fs::rename(&tmp, &path).map_err(|error| state_io(&path, "rename quiesce sidecar", error))?;
    Ok(path)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CowCaptureSidecar {
    version: u32,
    manifest: Hash,
    parent_manifest: Hash,
    mem_size: u64,
    upper_dev: u64,
    upper_ino: u64,
    dirty_log: Value,
}

fn cow_capture_sidecar_path(config: &RuntimeConfigV1, manifest: &Hash) -> PathBuf {
    config
        .sandbox_dir
        .join(format!("vmstate-{}.cow.json", hash_to_hex(manifest)))
}

fn write_cow_capture_sidecar(
    config: &RuntimeConfigV1,
    manifest: &Hash,
    parent_manifest: Hash,
    mem_size: u64,
    upper: &std::fs::Metadata,
    dirty_log: &[u8],
) -> Result<(), RuntimeError> {
    let sidecar = CowCaptureSidecar {
        version: 1,
        manifest: *manifest,
        parent_manifest,
        mem_size,
        upper_dev: upper.dev(),
        upper_ino: upper.ino(),
        dirty_log: serde_json::from_slice(dirty_log)
            .map_err(|error| invalid(format!("decode COW dirty log sidecar: {error}")))?,
    };
    let path = cow_capture_sidecar_path(config, manifest);
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    fs::write(&tmp, serde_json::to_vec(&sidecar).map_err(|error| invalid(error.to_string()))?)
        .map_err(|error| state_io(&tmp, "write COW capture sidecar", error))?;
    fs::rename(&tmp, &path).map_err(|error| state_io(&path, "rename COW capture sidecar", error))
}

fn read_cow_capture_sidecar(
    config: &RuntimeConfigV1,
    record: &PendingCheckpointRecord,
    upper: &std::fs::Metadata,
) -> Result<Option<DirtyUnionLog>, RuntimeError> {
    let path = cow_capture_sidecar_path(config, &record.manifest);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(state_io(&path, "read COW capture sidecar", error)),
    };
    let sidecar: CowCaptureSidecar = serde_json::from_slice(&bytes)
        .map_err(|error| invalid(format!("parse COW capture sidecar: {error}")))?;
    let Some(parent_manifest) = record.dirty_parent else {
        return Err(invalid("COW capture sidecar requires a parent"));
    };
    if sidecar.version != 1
        || sidecar.manifest != record.manifest
        || sidecar.parent_manifest != parent_manifest
        || sidecar.mem_size != record.mem_size
        || sidecar.upper_dev != upper.dev()
        || sidecar.upper_ino != upper.ino()
    {
        return Err(invalid("COW capture sidecar identity mismatch"));
    }
    let body = serde_json::to_vec(&sidecar.dirty_log)
        .map_err(|error| invalid(format!("serialize COW recovery dirty log: {error}")))?;
    DirtyUnionLog::parse(&body, Some(record.mem_size))
        .map(Some)
        .map_err(|error| error.to_runtime_error())
}

fn read_quiesce_sidecar(
    config: &RuntimeConfigV1,
    manifest: &Hash,
) -> Result<Option<GuestQuiesce>, RuntimeError> {
    let path = quiesce_sidecar_path(config, manifest);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(state_io(&path, "read quiesce sidecar", error)),
    };
    let sidecar: QuiesceSidecar = serde_json::from_slice(&bytes).map_err(|error| {
        invalid(format!(
            "quiesce sidecar {} is malformed: {error}",
            path.display()
        ))
    })?;
    if sidecar.version != QUIESCE_SIDECAR_VERSION {
        return Err(invalid(format!(
            "quiesce sidecar {} has unsupported version {}",
            path.display(),
            sidecar.version
        )));
    }
    GuestQuiesce::from_kind(&sidecar.kind, sidecar.seq).map(Some)
}

const CHECKPOINT_QUIESCE_SEQ: u64 = 700_000_001;

fn operation_stderr_log_path(
    config: &RuntimeConfigV1,
    kind: &str,
    op_id: &str,
    seq: u64,
) -> PathBuf {
    let digest = blake3::hash(op_id.as_bytes()).to_hex();
    config.sandbox_dir.join(format!(
        "{kind}-{}-{seq}.stderr.log",
        &digest.as_str()[..16]
    ))
}

fn capture_stderr_log_path(config: &RuntimeConfigV1, op_id: &str, seq: u64) -> PathBuf {
    operation_stderr_log_path(config, "capture", op_id, seq)
}

fn prefault_stderr_log_path(config: &RuntimeConfigV1, op_id: &str, seq: u64) -> PathBuf {
    operation_stderr_log_path(config, "prefault", op_id, seq)
}

/// Build the `memsnap serve --firecracker` [`ProcessSpec`] for a restore:
/// binds front (Firecracker UFFD) and backend (nydusd cooperative UFFD)
/// listeners before either peer loads. Nearest-first read-only parent memory
/// layers are passed as repeated `--parent-store` flags.
pub fn memsnap_serve_process_spec(
    config: &RuntimeConfigV1,
    paths: &SandboxPaths,
    manifest: &Hash,
    memsnap_binary: &Path,
    parent_stores: &[PathBuf],
) -> Result<ProcessSpec, RuntimeError> {
    let (front, backend) = serve_socket_paths(paths);
    let log = serve_log_path(config);
    memsnap_serve_spec_with_sockets(
        config,
        manifest,
        memsnap_binary,
        &front,
        &backend,
        parent_stores,
        &log,
    )
}

fn memsnap_serve_spec_with_sockets(
    config: &RuntimeConfigV1,
    manifest: &Hash,
    memsnap_binary: &Path,
    front: &Path,
    backend: &Path,
    parent_stores: &[PathBuf],
    log: &Path,
) -> Result<ProcessSpec, RuntimeError> {
    if manifest.is_zero() {
        return Err(invalid("memsnap serve requires a non-zero manifest"));
    }
    validate_socket_path(front).map_err(RuntimeError::from)?;
    validate_socket_path(backend).map_err(RuntimeError::from)?;
    require_executable(memsnap_binary, "memsnap binary")?;
    let mut spec = ProcessSpec::new(memsnap_binary)
        .arg("serve")
        .arg("--firecracker")
        .arg("--manifest")
        .arg(hash_to_hex(manifest))
        .arg("--store")
        .arg(&config.store);
    for parent_store in parent_stores {
        spec = spec.arg("--parent-store").arg(parent_store);
    }
    Ok(spec
        .arg("--sock")
        .arg(front)
        .arg("--backend-sock")
        .arg(backend)
        .current_dir(&config.sandbox_dir)
        .stdin(StdioSpec::Null)
        .stdout(StdioSpec::Append(log.to_path_buf()))
        .stderr(StdioSpec::Append(log.to_path_buf()))
        .env_remove(MEMSERVE_SOCK_ENV))
}

#[allow(clippy::too_many_arguments)]
fn memsnap_cow_serve_spec_with_sockets(
    config: &RuntimeConfigV1,
    manifest: &Hash,
    memsnap_binary: &Path,
    front: &Path,
    backend: &Path,
    parent_stores: &[PathBuf],
    log: &Path,
    template: &Arc<CowTemplate>,
    fc_api: &Path,
) -> Result<ProcessSpec, RuntimeError> {
    let vcpus = config
        .firecracker
        .as_ref()
        .ok_or_else(|| invalid("COW requires Firecracker settings"))?
        .vcpu_count;
    Ok(memsnap_serve_spec_with_sockets(
        config,
        manifest,
        memsnap_binary,
        front,
        backend,
        parent_stores,
        log,
    )?
    .arg("--cow")
    .arg("--cow-lower-fd")
    .arg(COW_LOWER_FD.to_string())
    .arg("--cow-mem-size")
    .arg(template.mem_size().to_string())
    .arg("--cow-fc-api")
    .arg(fc_api)
    .arg("--cow-vcpus")
    .arg(vcpus.to_string())
    .inherit_fd(template.lower().as_raw_fd(), COW_LOWER_FD))
}

/// Build the Firecracker [`ProcessSpec`]: `firecracker --api-sock <sock>
/// --id <sandbox-id>`, working directory the vhost socket directory
/// (`config.socket_dir`, so the portable boot `"vhost.sock"` resolves to the
/// sandbox's own nydusd socket and parent vmstate is child-portable), stdin
/// the caller-owned serial FIFO fd, stdout the guest serial log, stderr the
/// FC log.
pub fn firecracker_process_spec(
    config: &RuntimeConfigV1,
    paths: &SandboxPaths,
    fifo: &File,
    sandbox_id: &str,
) -> Result<ProcessSpec, RuntimeError> {
    let fc = config
        .firecracker
        .as_ref()
        .ok_or_else(|| invalid("fs_only backend requires firecracker settings"))?;
    validate_socket_path(&paths.firecracker_api_socket).map_err(RuntimeError::from)?;
    let media = sandbox_media_paths(config);
    let fc_stderr = if config.mem.is_cow() {
        media.firecracker_log.with_file_name("fc-agent.log")
    } else {
        media.firecracker_log.clone()
    };
    let mut spec = ProcessSpec::new(&fc.binary)
        .arg("--api-sock")
        .arg(&paths.firecracker_api_socket)
        .arg("--id")
        .arg(format!("agentvfs-fc-{sandbox_id}"))
        .current_dir(&config.socket_dir)
        .stdin(StdioSpec::Fd(fifo.as_raw_fd()))
        .stdout(StdioSpec::File(media.guest_log))
        .stderr(StdioSpec::File(fc_stderr))
        .env_remove(MEMSERVE_SOCK_ENV)
        .env_remove(COW_AGENT_SOCK_ENV)
        .env_remove(COW_BACKEND_SOCK_ENV);
    if config.mem.is_cow() {
        let (front, _) = serve_socket_paths(paths);
        spec = spec
            .arg("--log-path")
            .arg(&media.firecracker_log)
            .env(COW_AGENT_SOCK_ENV, front.as_os_str());
    }
    Ok(spec)
}

/// Create (or replace an existing FIFO at) `path` with mode `0600`.
pub fn ensure_fifo(path: &Path) -> Result<(), RuntimeError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_fifo() => {
            fs::remove_file(path).map_err(|error| state_io(path, "remove stale fifo", error))?;
        }
        Ok(_) => {
            return Err(invalid(format!(
                "refusing to replace non-FIFO path {}",
                path.display()
            )))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(state_io(path, "stat fifo", error)),
    }
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| invalid(format!("fifo path {} contains NUL", path.display())))?;
    // SAFETY: c_path is a valid NUL-terminated path string.
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    if rc != 0 {
        return Err(state_io(path, "mkfifo", io::Error::last_os_error()));
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|error| state_io(path, "chmod fifo", error))?;
    Ok(())
}

/// Open a FIFO read/write non-blocking so the host keeps both ends alive
/// and never blocks on open.
pub fn open_fifo_nonblocking(path: &Path) -> Result<File, RuntimeError> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| state_io(path, "open fifo", error))
}

fn is_socket_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_socket())
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// UDS HTTP client (Firecracker API and nydusd control verbs)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HttpError {
    Connect {
        socket: String,
        reason: String,
    },
    Io {
        socket: String,
        reason: String,
    },
    Timeout {
        socket: String,
        timeout_ms: u64,
    },
    Protocol {
        socket: String,
        reason: String,
    },
    Status {
        socket: String,
        status: u16,
        body: String,
    },
    Json {
        socket: String,
        reason: String,
    },
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HttpError::Connect { socket, reason } => {
                write!(f, "connect {socket} failed: {reason}")
            }
            HttpError::Io { socket, reason } => write!(f, "HTTP I/O on {socket}: {reason}"),
            HttpError::Timeout { socket, timeout_ms } => {
                write!(f, "HTTP request on {socket} timed out after {timeout_ms}ms")
            }
            HttpError::Protocol { socket, reason } => {
                write!(f, "malformed HTTP response on {socket}: {reason}")
            }
            HttpError::Status {
                socket,
                status,
                body,
            } => write!(f, "HTTP {status} from {socket}: {body}"),
            HttpError::Json { socket, reason } => {
                write!(f, "invalid JSON response from {socket}: {reason}")
            }
        }
    }
}

impl std::error::Error for HttpError {}

fn is_timeout_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

fn parse_content_length(headers: &str) -> Result<Option<usize>, String> {
    let mut length = None;
    for line in headers.lines().skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            let parsed = value
                .trim()
                .parse::<usize>()
                .map_err(|error| format!("invalid Content-Length {:?}: {error}", value.trim()))?;
            length = Some(parsed);
        }
    }
    Ok(length)
}

fn http_response_complete(raw: &[u8]) -> bool {
    let Some(header_end) = find_header_end(raw) else {
        return false;
    };
    let Ok(header_text) = std::str::from_utf8(&raw[..header_end]) else {
        return false;
    };
    let Some(status_line) = header_text.split("\r\n").next() else {
        return false;
    };
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/") {
        return false;
    }
    let Some(status) = parts.next().and_then(|token| token.parse::<u16>().ok()) else {
        return false;
    };
    if status == 204 || status == 304 || (100..200).contains(&status) {
        return true;
    }
    match parse_content_length(header_text) {
        Ok(Some(length)) => raw.len() >= header_end + 4 + length,
        Ok(None) | Err(_) => false,
    }
}

fn parse_http_response(socket: &Path, raw: &[u8]) -> Result<HttpResponse, HttpError> {
    let socket_string = socket.display().to_string();
    let Some(header_end) = find_header_end(raw) else {
        return Err(HttpError::Protocol {
            socket: socket_string,
            reason: "connection closed before HTTP headers".into(),
        });
    };
    let header_bytes = &raw[..header_end];
    let header_text = std::str::from_utf8(header_bytes).map_err(|error| HttpError::Protocol {
        socket: socket_string.clone(),
        reason: format!("non-UTF-8 HTTP headers: {error}"),
    })?;
    let mut lines = header_text.split("\r\n");
    let status_line = lines.next().ok_or_else(|| HttpError::Protocol {
        socket: socket_string.clone(),
        reason: "empty HTTP response".into(),
    })?;
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/") {
        return Err(HttpError::Protocol {
            socket: socket_string.clone(),
            reason: format!("invalid status line {status_line:?}"),
        });
    }
    let status = parts
        .next()
        .and_then(|token| token.parse::<u16>().ok())
        .ok_or_else(|| HttpError::Protocol {
            socket: socket_string.clone(),
            reason: format!("invalid status code in {status_line:?}"),
        })?;
    let content_length =
        parse_content_length(header_text).map_err(|reason| HttpError::Protocol {
            socket: socket_string.clone(),
            reason,
        })?;
    let body_bytes = &raw[header_end + 4..];
    if let Some(length) = content_length {
        if body_bytes.len() < length {
            return Err(HttpError::Protocol {
                socket: socket_string,
                reason: format!(
                    "truncated HTTP body: got {} bytes, Content-Length {length}",
                    body_bytes.len()
                ),
            });
        }
    }
    Ok(HttpResponse {
        status,
        body: String::from_utf8_lossy(body_bytes).into_owned(),
    })
}

/// Issue one HTTP/1.1 request over a Unix socket (`Connection: close`).
/// A `None` body sends no `Content-Length` header (the nydusd checkpoint
/// verb requires an empty request body). Non-2xx statuses are returned as a
/// normal response; use [`unix_http_checked`] to treat them as errors.
pub fn unix_http_request(
    socket: &Path,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout_ms: u64,
) -> Result<HttpResponse, HttpError> {
    let socket_string = socket.display().to_string();
    let mut stream = UnixStream::connect(socket).map_err(|error| HttpError::Connect {
        socket: socket_string.clone(),
        reason: error.to_string(),
    })?;
    let timeout = Duration::from_millis(timeout_ms.max(1));
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let mut request =
        format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    if let Some(payload) = body {
        request.push_str("Content-Type: application/json\r\n");
        request.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    request.push_str("\r\n");
    if let Some(payload) = body {
        request.push_str(payload);
    }
    if let Err(error) = stream.write_all(request.as_bytes()) {
        if is_timeout_error(&error) {
            return Err(HttpError::Timeout {
                socket: socket_string,
                timeout_ms,
            });
        }
        return Err(HttpError::Io {
            socket: socket_string,
            reason: error.to_string(),
        });
    }
    let _ = stream.flush();
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                raw.extend_from_slice(&chunk[..read]);
                if http_response_complete(&raw) {
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if is_timeout_error(&error) => {
                return Err(HttpError::Timeout {
                    socket: socket_string,
                    timeout_ms,
                })
            }
            Err(error) => {
                return Err(HttpError::Io {
                    socket: socket_string,
                    reason: error.to_string(),
                })
            }
        }
    }
    parse_http_response(socket, &raw)
}

/// Like [`unix_http_request`], returning the response body only for 2xx
/// statuses and mapping non-2xx into [`HttpError::Status`].
pub fn unix_http_checked(
    socket: &Path,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout_ms: u64,
) -> Result<String, HttpError> {
    let response = unix_http_request(socket, method, path, body, timeout_ms)?;
    if !(200..300).contains(&response.status) {
        let mut excerpt = response.body;
        if excerpt.len() > 2048 {
            excerpt.truncate(2048);
        }
        return Err(HttpError::Status {
            socket: socket.display().to_string(),
            status: response.status,
            body: excerpt,
        });
    }
    Ok(response.body)
}

/// Checked request whose response body must be a JSON document.
pub fn unix_http_checked_json(
    socket: &Path,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout_ms: u64,
) -> Result<Value, HttpError> {
    let body = unix_http_checked(socket, method, path, body, timeout_ms)?;
    if body.trim().is_empty() {
        return Err(HttpError::Json {
            socket: socket.display().to_string(),
            reason: "empty response body".into(),
        });
    }
    serde_json::from_str(&body).map_err(|error| HttpError::Json {
        socket: socket.display().to_string(),
        reason: error.to_string(),
    })
}

fn http_error_to_runtime(error: HttpError, phase: &str) -> RuntimeError {
    match error {
        HttpError::Timeout { timeout_ms, .. } => RuntimeError::Timeout {
            phase: phase.to_string(),
            timeout_ms,
        },
        other => invalid(format!("{phase}: {other}")),
    }
}

fn fc_call(
    socket: &Path,
    method: &str,
    path: &str,
    body: Option<&Value>,
    timeout_ms: u64,
    phase: &str,
) -> Result<String, RuntimeError> {
    let payload = match body {
        Some(value) => Some(
            serde_json::to_string(value)
                .map_err(|error| invalid(format!("{phase}: serialize request: {error}")))?,
        ),
        None => None,
    };
    unix_http_checked(socket, method, path, payload.as_deref(), timeout_ms)
        .map_err(|error| http_error_to_runtime(error, phase))
}

struct NydusdStatus {
    branch: String,
    head: Option<String>,
    commit: Option<String>,
    runtime_snapshot_ref: Option<String>,
    runtime_compat: Option<RuntimeCompat>,
}

fn fetch_nydusd_status(
    api_socket: &Path,
    timeout_ms: u64,
    phase: &str,
) -> Result<NydusdStatus, RuntimeError> {
    let value = unix_http_checked_json(
        api_socket,
        "GET",
        "/api/v2/agentvfs/status",
        None,
        timeout_ms,
    )
    .map_err(|error| http_error_to_runtime(error, phase))?;
    let branch = value
        .get("branch")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(format!("{phase}: status response missing branch")))?
        .to_string();
    let head = value
        .get("head")
        .and_then(Value::as_str)
        .map(str::to_string);
    let commit = value
        .get("commit")
        .and_then(Value::as_str)
        .map(str::to_string);
    let runtime_snapshot_ref = value
        .get("runtime_snapshot_ref")
        .and_then(Value::as_str)
        .map(str::to_string);
    let runtime_compat = match value.get("runtime_compat") {
        None | Some(Value::Null) => None,
        Some(raw) => Some(
            serde_json::from_value::<RuntimeCompat>(raw.clone()).map_err(|error| {
                invalid(format!(
                    "{phase}: status runtime_compat is malformed: {error}"
                ))
            })?,
        ),
    };
    Ok(NydusdStatus {
        branch,
        head,
        commit,
        runtime_snapshot_ref,
        runtime_compat,
    })
}

/// Strict FC API call requiring an empty 204 body (state-only snapshot
/// create/load, VM pause/resume, pre-fault). Any body is treated as an error.
fn fc_call_empty(
    socket: &Path,
    method: &str,
    path: &str,
    body: Option<&Value>,
    timeout_ms: u64,
    phase: &str,
) -> Result<(), RuntimeError> {
    let payload = match body {
        Some(value) => Some(
            serde_json::to_string(value)
                .map_err(|error| invalid(format!("{phase}: serialize request: {error}")))?,
        ),
        None => None,
    };
    let response = unix_http_request(socket, method, path, payload.as_deref(), timeout_ms)
        .map_err(|error| http_error_to_runtime(error, phase))?;
    if response.status != 204 || !response.body.is_empty() {
        let mut excerpt = response.body;
        if excerpt.len() > 2048 {
            excerpt.truncate(2048);
        }
        return Err(invalid(format!(
            "{phase}: expected HTTP 204 with empty body, got HTTP {} body {:?}",
            response.status, excerpt
        )));
    }
    Ok(())
}

struct PreparedRuntimeFs {
    tree: Hash,
    expected_old: Option<Hash>,
}

#[derive(Clone, Copy, Debug)]
struct PublishedCheckpointHash {
    commit: Hash,
    tree: Hash,
}

fn runtime_prepare_checked(
    api_socket: &Path,
    branch: &str,
    timeout_ms: u64,
) -> Result<PreparedRuntimeFs, RuntimeError> {
    let value = unix_http_checked_json(
        api_socket,
        "POST",
        "/api/v2/agentvfs/runtime/prepare",
        None,
        timeout_ms,
    )
    .map_err(|error| http_error_to_runtime(error, "runtime-prepare"))?;
    let branch_seen = value
        .get("branch")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("runtime prepare response missing branch"))?;
    if branch_seen != branch {
        return Err(invalid(format!(
            "runtime prepare branch {branch_seen:?} != mounted branch {branch:?}"
        )));
    }
    let tree_hex = value
        .get("tree")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("runtime prepare response missing tree"))?;
    let tree = parse_hash_hex(tree_hex, "runtime prepare tree")?;
    let expected_old = match value.get("expected_old") {
        None | Some(Value::Null) => None,
        Some(Value::String(hex)) => Some(parse_hash_hex(hex, "runtime prepare expected_old")?),
        Some(other) => {
            return Err(invalid(format!(
                "runtime prepare expected_old must be a hex string or null, got {other}"
            )))
        }
    };
    Ok(PreparedRuntimeFs { tree, expected_old })
}

fn fc_version_stdout(fc_binary: &Path) -> Result<String, RuntimeError> {
    let output = std::process::Command::new(fc_binary)
        .arg("--version")
        .output()
        .map_err(|error| {
            invalid(format!(
                "run firecracker --version {}: {error}",
                fc_binary.display()
            ))
        })?;
    if !output.status.success() {
        return Err(invalid(format!(
            "firecracker --version exited {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    // Firecracker's CLI prints the version line and its logger then emits a
    // timestamped "Firecracker exiting successfully" line on stdout. The
    // version declaration line is the stable RuntimeCompat identity.
    let version = raw
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("Firecracker v"))
        .or_else(|| raw.lines().map(str::trim).find(|line| !line.is_empty()))
        .unwrap_or("")
        .to_string();
    if version.is_empty() {
        return Err(invalid("firecracker --version produced empty stdout"));
    }
    if version.len() > 256 {
        return Err(invalid(format!(
            "firecracker --version line is {} bytes, over the 256-byte RuntimeCompat bound",
            version.len()
        )));
    }
    Ok(version)
}

fn uname_machine() -> Result<String, RuntimeError> {
    let mut uts = unsafe { std::mem::zeroed::<libc::utsname>() };
    if unsafe { libc::uname(&mut uts) } != 0 {
        return Err(invalid(format!(
            "uname failed: {}",
            io::Error::last_os_error()
        )));
    }
    let cstr = unsafe { std::ffi::CStr::from_ptr(uts.machine.as_ptr()) };
    cstr.to_str()
        .map(str::to_string)
        .map_err(|error| invalid(format!("uname machine is not UTF-8: {error}")))
}

fn runtime_compat_for_config(config: &RuntimeConfigV1) -> Result<RuntimeCompat, RuntimeError> {
    let fc = config
        .firecracker
        .as_ref()
        .ok_or_else(|| invalid("live_deferred runtime requires firecracker settings"))?;
    let version = fc_version_stdout(&fc.binary)?;
    let mem_bytes = fc
        .mem_size_mib
        .checked_mul(BYTES_PER_MIB)
        .ok_or_else(|| invalid("firecracker mem_size_mib overflows bytes"))?;
    if mem_bytes == 0 || !mem_bytes.is_multiple_of(PAGE_BYTES) {
        return Err(invalid(format!(
            "runtime compat mem_bytes {mem_bytes} must be non-zero 4096-aligned"
        )));
    }
    let vcpus = u32::from(fc.vcpu_count);
    if vcpus == 0 {
        return Err(invalid("runtime compat vcpus must be non-zero"));
    }
    let arch = uname_machine()?;
    let arch_json = serde_json::to_string(&arch)
        .map_err(|error| invalid(format!("serialize arch: {error}")))?;
    let backend = if config.mem.is_cow() {
        "cow_adaptive_v1"
    } else {
        "uffd"
    };
    let machine = format!(
        "{{\"arch\":{arch_json},\"config\":{{\"mem_size_mib\":{},\"vcpu_count\":{},\"mem_backend\":\"{backend}\"}}}}",
        fc.mem_size_mib, fc.vcpu_count
    );
    Ok(RuntimeCompat::new(
        "firecracker",
        &version,
        mem_bytes,
        vcpus,
        &machine,
    ))
}

fn firecracker_mem_bytes(config: &RuntimeConfigV1) -> Result<u64, RuntimeError> {
    let fc = config
        .firecracker
        .as_ref()
        .ok_or_else(|| invalid("live_deferred backend requires firecracker settings"))?;
    let mem_bytes = fc
        .mem_size_mib
        .checked_mul(BYTES_PER_MIB)
        .ok_or_else(|| invalid("firecracker mem_size_mib overflows bytes"))?;
    if mem_bytes == 0 || !mem_bytes.is_multiple_of(PAGE_BYTES) {
        return Err(invalid(format!(
            "guest mem size {mem_bytes} is not a non-zero 4096 multiple"
        )));
    }
    Ok(mem_bytes)
}

fn read_cas_current(
    store_root: &Path,
    parent_layers: &[PathBuf],
    branch: &str,
) -> Result<Option<(Hash, crate::commit::Commit)>, RuntimeError> {
    if !store_root.join("version").exists() {
        return Ok(None);
    }
    let store = open_object_store_read_only_layered(store_root, parent_layers)?;
    let Some(target) = store
        .read_ref(branch)
        .map_err(|error| invalid(format!("read branch ref {branch}: {error}")))?
    else {
        return Ok(None);
    };
    let tag = store.object_tag(&target).map_err(|error| {
        invalid(format!(
            "read branch target {}: {error}",
            hash_to_hex(&target)
        ))
    })?;
    if tag.as_slice() != COMMIT_TAG {
        return Ok(Some((
            target,
            crate::commit::Commit::new(target, Vec::new(), 0),
        )));
    }
    let commit = store
        .read_commit(&target)
        .map_err(|error| invalid(format!("read commit {}: {error}", hash_to_hex(&target))))?;
    Ok(Some((target, commit)))
}

/// Verify the current CAS head is exactly the publication this transaction
/// intended: tree, manifest (`runtime_snapshot_ref`), RuntimeCompat and
/// single parent equal to the prepared `expected_old`. Used after a lost or
/// ambiguous `runtime_publish` response; never fabricates a commit.
fn commit_matches_publication(
    commit: &crate::commit::Commit,
    prepared: &PreparedRuntimeFs,
    manifest: &Hash,
    compat: &RuntimeCompat,
) -> bool {
    let expected_parent_ok = match prepared.expected_old {
        Some(old) => commit.parents.as_slice() == [old],
        None => commit.parents.is_empty(),
    };
    commit.tree == prepared.tree
        && commit.runtime_snapshot_ref == Some(*manifest)
        && commit.runtime_compat.as_ref() == Some(compat)
        && expected_parent_ok
}

fn reconcile_published_commit_exact(
    config: &RuntimeConfigV1,
    parent_layers: &[PathBuf],
    prepared: &PreparedRuntimeFs,
    manifest: &Hash,
    compat: &RuntimeCompat,
    require_commit: Option<Hash>,
) -> Result<Option<Hash>, RuntimeError> {
    let Some((target, commit)) = read_cas_current(&config.store, parent_layers, &config.branch)?
    else {
        return Ok(None);
    };
    if !commit_matches_publication(&commit, prepared, manifest, compat) {
        return Ok(None);
    }
    if let Some(expected) = require_commit {
        if target != expected {
            return Ok(None);
        }
    }
    Ok(Some(target))
}

/// Verify the current CAS head is exactly the publication this transaction
/// intended: tree, manifest (`runtime_snapshot_ref`), RuntimeCompat and
/// single parent equal to the prepared `expected_old`. Used after a lost or
/// ambiguous `runtime_publish` response; never fabricates a commit.
fn reconcile_published_commit(
    config: &RuntimeConfigV1,
    parent_layers: &[PathBuf],
    prepared: &PreparedRuntimeFs,
    manifest: &Hash,
    compat: &RuntimeCompat,
) -> Result<Option<Hash>, RuntimeError> {
    reconcile_published_commit_exact(config, parent_layers, prepared, manifest, compat, None)
}

fn publish_runtime_checkpoint(
    config: &RuntimeConfigV1,
    api_socket: &Path,
    parent_layers: &[PathBuf],
    prepared: &PreparedRuntimeFs,
    manifest: &Hash,
    compat: &RuntimeCompat,
    timeout_ms: u64,
) -> Result<PublishedCheckpointHash, RuntimeError> {
    let body = json!({
        "tree": hash_to_hex(&prepared.tree),
        "expected_old": prepared.expected_old.map(|old| hash_to_hex(&old)),
        "manifest": hash_to_hex(manifest),
        "vmm": compat.vmm,
        "vmm_version": compat.vmm_version,
        "mem_bytes": compat.mem_bytes,
        "vcpus": compat.vcpus,
        "machine": compat.machine,
    });
    let payload = serde_json::to_string(&body)
        .map_err(|error| invalid(format!("serialize runtime publish: {error}")))?;
    let response = match unix_http_request(
        api_socket,
        "POST",
        "/api/v2/agentvfs/runtime/publish",
        Some(&payload),
        timeout_ms,
    ) {
        Ok(response) => response,
        Err(error) => {
            if let Some(commit) =
                reconcile_published_commit(config, parent_layers, prepared, manifest, compat)?
            {
                return Ok(PublishedCheckpointHash {
                    commit,
                    tree: prepared.tree,
                });
            }
            return Err(match error {
                HttpError::Timeout { timeout_ms, .. } => RuntimeError::Timeout {
                    phase: "runtime-publish".into(),
                    timeout_ms,
                },
                other => invalid(format!("runtime-publish: {other}")),
            });
        }
    };
    if response.status == 200 {
        let parsed = serde_json::from_str::<Value>(&response.body)
            .ok()
            .and_then(|value| {
                let commit_hex = value.get("commit")?.as_str()?;
                let root_hex = value.get("root")?.as_str()?;
                let commit = parse_hash_hex(commit_hex, "runtime publish commit").ok()?;
                let root = parse_hash_hex(root_hex, "runtime publish root").ok()?;
                Some((commit, root))
            });
        if let Some((commit, root)) = parsed {
            if root != prepared.tree {
                return Err(invalid(format!(
                    "runtime publish 200 root {} != prepared tree {}",
                    hash_to_hex(&root),
                    hash_to_hex(&prepared.tree)
                )));
            }
            match reconcile_published_commit_exact(
                config,
                parent_layers,
                prepared,
                manifest,
                compat,
                Some(commit),
            )? {
                Some(commit) => {
                    return Ok(PublishedCheckpointHash { commit, tree: root });
                }
                None => {
                    return Err(invalid(format!(
                        "runtime publish 200 commit {} root {} does not match exact CAS truth (tree/manifest/compat/parent/head)",
                        hash_to_hex(&commit),
                        hash_to_hex(&root)
                    )));
                }
            }
        }
        // A 200 whose body was lost/malformed/invalid is an ambiguous
        // success: accept only exact reconciled CAS truth, never a
        // fabricated commit.
        if let Some(commit) =
            reconcile_published_commit(config, parent_layers, prepared, manifest, compat)?
        {
            return Ok(PublishedCheckpointHash {
                commit,
                tree: prepared.tree,
            });
        }
        return Err(invalid(format!(
            "runtime publish returned malformed 200 body: {:?}",
            response.body.chars().take(512).collect::<String>()
        )));
    }
    // Any non-200 (e.g. CAS WouldBlock 400) or uncertain success is
    // reconciled against exact CAS truth before reporting a conflict.
    if let Some(commit) =
        reconcile_published_commit(config, parent_layers, prepared, manifest, compat)?
    {
        return Ok(PublishedCheckpointHash {
            commit,
            tree: prepared.tree,
        });
    }
    let current =
        read_cas_current(&config.store, parent_layers, &config.branch)?.map(|(head, _)| head);
    let mut excerpt = response.body;
    if excerpt.len() > 2048 {
        excerpt.truncate(2048);
    }
    Err(RuntimeError::PublishConflict {
        expected_old: prepared.expected_old,
        current,
    })
}

fn capture_shape_to_pending(shape: &ManifestShape) -> PendingManifestShape {
    match shape {
        ManifestShape::RootDense => PendingManifestShape::RootDense,
        ManifestShape::DiffDenseFlatten => PendingManifestShape::DiffDenseFlatten,
        ManifestShape::DiffSparse { parent } => {
            PendingManifestShape::DiffSparse { parent: *parent }
        }
    }
}

fn pending_shape_to_capture(shape: &PendingManifestShape) -> ManifestShape {
    match shape {
        PendingManifestShape::RootDense => ManifestShape::RootDense,
        PendingManifestShape::DiffDenseFlatten => ManifestShape::DiffDenseFlatten,
        PendingManifestShape::DiffSparse { parent } => {
            ManifestShape::DiffSparse { parent: *parent }
        }
    }
}

fn pending_expectation(record: &PendingCheckpointRecord) -> ManifestExpectation {
    ManifestExpectation {
        manifest: record.manifest,
        fs_root: record.tree,
        mem_size: record.mem_size,
        shape: pending_shape_to_capture(&record.shape),
        expected_depth: record.manifest_depth,
        tail_hash: record.tail_hash,
    }
}

/// Classify a pending capture from backend truth (store manifest + closure
/// validation), never from cached metadata alone. Missing manifests are
/// `MissingArtifact`; present-but-invalid or pending-marked lost artifacts are
/// `Lost`.
fn classify_pending_recovery_artifact(
    record: &PendingCheckpointRecord,
    parent_layers: &[PathBuf],
) -> PendingArtifactState {
    if matches!(record.state, PendingState::Lost | PendingState::Invalidated) {
        return PendingArtifactState::Lost;
    }
    if record.artifact_ref().validate().is_err() {
        return PendingArtifactState::Lost;
    }
    let expectation = pending_expectation(record);
    if validate_landed_manifest_layered(&record.store, parent_layers, &expectation).is_ok() {
        return PendingArtifactState::ValidatedLandedManifest;
    }
    let manifest_present = open_memory_layers_read_only_cfg(&record.store, parent_layers)
        .ok()
        .and_then(|layers| layered_manifest_head(&layers, &record.manifest).ok())
        .is_some();
    if manifest_present {
        PendingArtifactState::Lost
    } else {
        PendingArtifactState::MissingArtifact
    }
}

fn verify_vmstate_tail(
    vmstate: &Path,
    expected_tail: &Hash,
    max_bytes: u64,
) -> Result<(), RuntimeError> {
    let metadata = fs::metadata(vmstate)
        .map_err(|error| invalid(format!("stat vmstate {}: {error}", vmstate.display())))?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(invalid(format!(
            "vmstate {} is missing or empty",
            vmstate.display()
        )));
    }
    if metadata.len() > max_bytes {
        return Err(invalid(format!(
            "vmstate {} is {} bytes, over {max_bytes}",
            vmstate.display(),
            metadata.len()
        )));
    }
    let bytes = fs::read(vmstate)
        .map_err(|error| invalid(format!("read vmstate {}: {error}", vmstate.display())))?;
    let mut body = (bytes.len() as u64).to_le_bytes().to_vec();
    body.extend_from_slice(&bytes);
    let actual = crate::hash::object_hash(MTAIL_TAG, &body);
    if actual != *expected_tail {
        return Err(invalid(format!(
            "vmstate {} tail hash {} != manifest tail {}",
            vmstate.display(),
            hash_to_hex(&actual),
            hash_to_hex(expected_tail)
        )));
    }
    Ok(())
}

fn executable_candidate(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn resolve_memsnap_binary(config: &RuntimeConfigV1) -> Result<PathBuf, RuntimeError> {
    let mut candidates = Vec::new();
    if let Some(value) = std::env::var_os(MEMSNAP_BINARY_ENV) {
        if !value.is_empty() {
            candidates.push(PathBuf::from(value));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("memsnap"));
            if let Some(parent) = dir.parent() {
                candidates.push(parent.join("memsnap"));
            }
        }
    }
    if let Some(dir) = config.nydusd.binary.parent() {
        candidates.push(dir.join("memsnap"));
    }
    for candidate in &candidates {
        if executable_candidate(candidate) {
            return Ok(candidate.clone());
        }
    }
    Err(invalid(format!(
        "memsnap binary not found; set {MEMSNAP_BINARY_ENV} or place memsnap next to the runtime/nydusd binary"
    )))
}

fn parse_hash_hex(hex: &str, label: &str) -> Result<Hash, RuntimeError> {
    let hash = hex_to_hash_strict(hex)
        .ok_or_else(|| invalid(format!("{label} is not a 64-char hash: {hex:?}")))?;
    if hash.is_zero() {
        return Err(invalid(format!("{label} must be non-zero")));
    }
    Ok(hash)
}

// ---------------------------------------------------------------------------
// Guest serial log reader and control protocol
// ---------------------------------------------------------------------------

struct GuestLogWatcher {
    fd: OwnedFd,
}

impl GuestLogWatcher {
    fn new(path: &Path) -> io::Result<Self> {
        let directory = path.parent().unwrap_or_else(|| Path::new("."));
        let path = CString::new(directory.as_os_str().as_bytes())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let mask = libc::IN_MODIFY | libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO;
        if unsafe { libc::inotify_add_watch(fd.as_raw_fd(), path.as_ptr(), mask) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd })
    }

    fn wait(&self, timeout: Duration) -> io::Result<()> {
        let mut pollfd = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout_ms = timeout.as_millis().clamp(1, i32::MAX as u128) as i32;
        let ready = unsafe { libc::poll(&mut pollfd, 1, timeout_ms) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                return Ok(());
            }
            return Err(error);
        }
        if ready == 0 {
            return Ok(());
        }
        if pollfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return Err(io::Error::other(format!(
                "guest log watch poll revents={}",
                pollfd.revents
            )));
        }
        let mut events = [0u8; 4096];
        loop {
            let read = unsafe {
                libc::read(
                    self.fd.as_raw_fd(),
                    events.as_mut_ptr().cast(),
                    events.len(),
                )
            };
            if read > 0 {
                continue;
            }
            if read == 0 {
                break;
            }
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if error.kind() == io::ErrorKind::WouldBlock {
                break;
            }
            return Err(error);
        }
        Ok(())
    }
}

fn wait_for_guest_log_event(
    watcher: Option<&GuestLogWatcher>,
    path: &Path,
    timeout: Duration,
) -> Result<(), RuntimeError> {
    if let Some(watcher) = watcher {
        return watcher
            .wait(timeout)
            .map_err(|error| state_io(path, "wait for guest log event", error));
    }
    std::thread::sleep(timeout.min(Duration::from_millis(20)));
    Ok(())
}

struct GuestLogReader {
    path: PathBuf,
    offset: u64,
    pending: Vec<u8>,
    file: Option<File>,
    watcher: Option<GuestLogWatcher>,
}

impl GuestLogReader {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            offset: 0,
            pending: Vec::new(),
            file: None,
            watcher: None,
        }
    }

    fn reset_path(&mut self, path: PathBuf) {
        self.path = path;
        self.offset = 0;
        self.pending.clear();
        self.file = None;
    }

    fn skip_to_end(&mut self) {
        self.offset = fs::metadata(&self.path).map(|meta| meta.len()).unwrap_or(0);
        self.pending.clear();
    }

    fn poll_lines(&mut self) -> Result<Vec<String>, RuntimeError> {
        Ok(self
            .poll_lines_with_offsets()?
            .into_iter()
            .map(|(line, _)| line)
            .collect())
    }

    fn poll_lines_with_offsets(&mut self) -> Result<Vec<(String, u64)>, RuntimeError> {
        if self.file.is_none() {
            self.file = match File::open(&self.path) {
                Ok(file) => Some(file),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(error) => return Err(state_io(&self.path, "open guest log", error)),
            };
        }
        let file = self.file.as_mut().expect("guest log file initialized");
        let length = file
            .metadata()
            .map_err(|error| state_io(&self.path, "stat guest log", error))?
            .len();
        if length < self.offset {
            self.offset = 0;
            self.pending.clear();
        }
        if length == self.offset {
            return Ok(Vec::new());
        }
        file.seek(SeekFrom::Start(self.offset))
            .map_err(|error| state_io(&self.path, "seek guest log", error))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|error| state_io(&self.path, "read guest log", error))?;
        self.offset += bytes.len() as u64;
        self.pending.extend_from_slice(&bytes);
        let mut lines = Vec::new();
        while let Some(position) = self.pending.iter().position(|&byte| byte == b'\n') {
            let line_end_offset = self.offset - self.pending.len() as u64 + position as u64 + 1;
            let mut line: Vec<u8> = self.pending.drain(..=position).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            lines.push((
                String::from_utf8_lossy(&line).trim().to_string(),
                line_end_offset,
            ));
        }
        Ok(lines)
    }
}

fn line_matches_marker_seq(line: &str, marker: &str, seq: u64) -> bool {
    let mut tokens = line.split_whitespace();
    if tokens.next() != Some(marker) {
        return false;
    }
    let want = format!("seq={seq}");
    tokens.any(|token| token == want)
}

fn line_matches_watchdog_seq(line: &str, seq: u64) -> bool {
    if !line.contains(RBDRAIN_WATCHDOG_MARKER) {
        return false;
    }
    let want = format!("seq={seq}");
    line.split_whitespace().any(|token| token == want)
}

fn parse_atverb_checkpoint_line(line: &str) -> Option<u64> {
    let mut tokens = line.split_whitespace();
    if tokens.next() != Some("ATVERB") {
        return None;
    }
    let seq = tokens.next()?.parse::<u64>().ok()?;
    if tokens.next() != Some("checkpoint") {
        return None;
    }
    Some(seq)
}

/// Whether the guest produced any output (ignoring host Firecracker/kernel
/// logger lines that share the serial log file) after `offset`.
fn guest_output_after_offset(guest_log: &Path, offset: u64) -> Option<String> {
    let Ok(bytes) = fs::read(guest_log) else {
        return Some("guest log unreadable".into());
    };
    if (bytes.len() as u64) < offset {
        return Some("guest log truncated".into());
    }
    let tail = &bytes[offset as usize..];
    let text = String::from_utf8_lossy(tail);
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.contains("[agentvfs-fc-")
            || trimmed.starts_with("[ ")
            || trimmed.starts_with('[')
        {
            continue;
        }
        return Some(trimmed.to_string());
    }
    None
}

/// Detect a fresh, unconsumed parked checkpoint boundary from guest output
/// read since the last guest-log cursor. Any sequence already claimed by this
/// VM is treated as used regardless of consumed/released state or offset, so
/// a reprinted ATVERB can never create a fresh boundary; only the exact
/// existing unconsumed boundary claimed by the same operation on the same VM
/// (a same-op retry) may be reused while the guest has not produced output
/// beyond that boundary and the VM identity is unchanged.
fn detect_fresh_parked_boundary(
    runtime: &mut SandboxRuntime,
    op_id: &crate::sandbox_runtime::OperationId,
) -> Result<Option<GuestQuiesce>, RuntimeError> {
    let Some(fc_handle) = runtime.firecracker else {
        return Err(invalid("firecracker process is not running"));
    };
    let identity = fc_handle.identity;
    if let Some(boundary) = runtime.parked_boundary.as_ref() {
        let guest_moved =
            guest_output_after_offset(&runtime.guest_reader.path, boundary.log_end_offset)
        .is_some();
        if !boundary.consumed
            && !boundary.released
            && !guest_moved
            && boundary.operation_id == *op_id
            && boundary.vm_pid == identity.pid
            && boundary.vm_start_ticks == identity.start_time_ticks
        {
            return Ok(Some(GuestQuiesce::ParkedGo { seq: boundary.seq }));
        }
    }
    let lines = runtime.guest_reader.poll_lines_with_offsets()?;
    let last = lines.iter().rev().find(|(line, _)| !line.trim().is_empty());
    let mut fresh = None;
    if let Some((line, end_offset)) = last {
        if let Some(seq) = parse_atverb_checkpoint_line(line) {
            let previously_used = runtime.claimed_parked_seqs.contains(&seq)
                || runtime
                    .parked_boundary
                    .as_ref()
                    .is_some_and(|boundary| boundary.seq == seq);
            if !previously_used {
                fresh = Some((seq, *end_offset));
            }
        }
    }
    runtime.parked_boundary = None;
    if let Some((seq, log_end_offset)) = fresh {
        runtime.claimed_parked_seqs.insert(seq);
        runtime.parked_boundary = Some(ParkedBoundary {
            seq,
            log_end_offset,
            vm_pid: identity.pid,
            vm_start_ticks: identity.start_time_ticks,
            operation_id: op_id.clone(),
            consumed: false,
            released: false,
        });
        return Ok(Some(GuestQuiesce::ParkedGo { seq }));
    }
    Ok(None)
}

fn file_contains_bytes(path: &Path, needle: &[u8]) -> bool {
    match fs::read(path) {
        Ok(bytes) => bytes.windows(needle.len()).any(|window| window == needle),
        Err(_) => false,
    }
}

enum RetainedLiveCapture {
    Root(Box<VerifiedRootCapture>),
    Diff(Box<DeferredLiveCapture>),
}

impl RetainedLiveCapture {
    fn artifact_ref(&self) -> CapturedArtifactRef {
        match self {
            RetainedLiveCapture::Root(capture) => capture.artifact_ref(),
            RetainedLiveCapture::Diff(capture) => capture.artifact_ref(),
        }
    }

    fn mark_resumed(&mut self, resumed_at_ns: u64) -> Result<(), CaptureError> {
        match self {
            RetainedLiveCapture::Root(capture) => capture.mark_resumed(resumed_at_ns),
            RetainedLiveCapture::Diff(capture) => capture.mark_vm_resumed(resumed_at_ns),
        }
    }

    fn is_resumed(&self) -> bool {
        match self {
            RetainedLiveCapture::Root(capture) => capture.is_resumed(),
            RetainedLiveCapture::Diff(capture) => capture.vm_resumed_at_ns().is_some(),
        }
    }

    fn land(
        &mut self,
        expected: &CapturedArtifactRef,
        force: bool,
        timeout_ms: Option<u64>,
    ) -> Result<crate::sandbox_runtime_capture::LandReceipt, CaptureError> {
        match self {
            RetainedLiveCapture::Root(capture) => {
                if force {
                    capture.force_land(expected, timeout_ms)
                } else {
                    capture.land(expected, timeout_ms)
                }
            }
            RetainedLiveCapture::Diff(capture) => {
                if force {
                    capture.force_land(expected, timeout_ms)
                } else {
                    capture.land(expected, timeout_ms)
                }
            }
        }
    }

    fn land_for_publication(
        &mut self,
        expected: &CapturedArtifactRef,
        timeout_ms: Option<u64>,
    ) -> Result<crate::sandbox_runtime_capture::LandReceipt, CaptureError> {
        match self {
            RetainedLiveCapture::Root(capture) => {
                capture.land_for_publication(expected, timeout_ms)
            }
            RetainedLiveCapture::Diff(capture) => {
                capture.land_for_publication(expected, timeout_ms)
            }
        }
    }

    fn discard_before_land(&mut self, timeout_ms: Option<u64>) {
        let _ = match self {
            RetainedLiveCapture::Root(capture) => capture.abort_before_land(timeout_ms),
            RetainedLiveCapture::Diff(capture) => capture.abort_before_land(timeout_ms),
        };
    }

    fn settle_dirty_baseline(
        &mut self,
        fc_api_socket: &Path,
        timeout_ms: Option<u64>,
    ) -> Result<DirtyUnionLog, CaptureError> {
        match self {
            RetainedLiveCapture::Root(capture) => {
                capture.settle_dirty_baseline(fc_api_socket, timeout_ms)
            }
            RetainedLiveCapture::Diff(_) => Err(CaptureError::State {
                detail: "parented diff capture has no root dirty baseline".into(),
            }),
        }
    }

    fn resume_gate(&mut self) -> Result<ResumeGate, CaptureError> {
        match self {
            RetainedLiveCapture::Root(capture) => capture.resume_gate(),
            RetainedLiveCapture::Diff(_) => Ok(ResumeGate {
                retained_capture_only: false,
                blocked_subsequent_boundaries: false,
            }),
        }
    }

    fn resume_gate_retained_capture_after_dirty_failure(
        &mut self,
    ) -> Result<ResumeGate, CaptureError> {
        match self {
            RetainedLiveCapture::Root(capture) => {
                capture.resume_gate_retained_capture_after_dirty_failure()
            }
            RetainedLiveCapture::Diff(_) => Err(CaptureError::State {
                detail: "retained-capture dirty-failure gate applies to the root dirty baseline"
                    .into(),
            }),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParkedBoundary {
    seq: u64,
    log_end_offset: u64,
    vm_pid: u32,
    vm_start_ticks: u64,
    operation_id: crate::sandbox_runtime::OperationId,
    consumed: bool,
    released: bool,
}

struct FamilyServeState {
    serve: MemsnapFamilyServe,
    refs: BTreeMap<RuntimeKey, PathBuf>,
    pair_indices: BTreeMap<RuntimeKey, usize>,
    pair_count: usize,
    available_pair_indices: BTreeSet<usize>,
    execution_seed: bool,
    seed_keepalive: bool,
    shutdown: bool,
    /// One long-lived pin set for an execution family's target closure.
    seed_pins: Option<LifetimeTargetPins>,
    /// Child lifetime pins retained until the shared family serve is
    /// confirmed reaped, unless seed_pins already protects the same closure.
    held_pins: Vec<LifetimeTargetPins>,
}

/// Outcome of a child release that also decides when retained lifetime pins
/// may be released.
enum FamilyPinRelease {
    /// No family: the child's own pins were dropped.
    NoFamily,
    /// The family still has other live child references; pins stay held by
    /// the family serve.
    Shared,
    /// The last child released and the family serve shutdown was confirmed;
    /// all family-held pins were dropped.
    FamilyStopped,
    /// The last child released but the family serve did not confirm exit;
    /// pins remain held for retry.
    ShutdownFailed(RuntimeError),
}

/// Shared owner of one family `memsnap serve` process referenced by all
/// loaded children of one fork. Ordinary families shut down after their last
/// child release; an execution seed retains its idle family and free pairs
/// for later batches until the seed is retired. Lifetime pins stay live-locked
/// until the serve shutdown is confirmed.
type FamilyRegistryMap = Mutex<BTreeMap<String, Arc<FamilyRuntime>>>;

struct FamilyRuntime {
    state: Mutex<FamilyServeState>,
    registry: Mutex<Weak<FamilyRegistryMap>>,
    identity: FamilyServeIdentity,
    serve_identity: ProcessIdentity,
    log_path: PathBuf,
}

fn socket_paths_match(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (fs::metadata(left), fs::metadata(right)) {
        (Ok(left), Ok(right)) => left.dev() == right.dev() && left.ino() == right.ino(),
        _ => false,
    }
}

impl FamilyRuntime {
    fn new(serve: MemsnapFamilyServe, refs: BTreeMap<RuntimeKey, PathBuf>) -> Self {
        let identity = serve.identity().clone();
        let serve_identity = serve.process_identity();
        let log_path = serve.log_path().to_path_buf();
        let pair_indices = serve
            .child_sockets()
            .iter()
            .enumerate()
            .filter_map(|(index, pair)| {
                refs.iter()
                    .find(|(_, front)| socket_paths_match(front, &pair.front))
                    .map(|(key, _)| (key.clone(), index))
            })
            .collect();
        let pair_count = serve.child_sockets().len();
        Self {
            registry: Mutex::new(Weak::new()),
            state: Mutex::new(FamilyServeState {
                serve,
                refs,
                pair_indices,
                pair_count,
                available_pair_indices: BTreeSet::new(),
                execution_seed: false,
                seed_keepalive: false,
                shutdown: false,
                seed_pins: None,
                held_pins: Vec::new(),
            }),
            identity,
            serve_identity,
            log_path,
        }
    }

    fn adopted(
        serve: MemsnapFamilyServe,
        refs: BTreeMap<RuntimeKey, PathBuf>,
        pair_indices: BTreeMap<RuntimeKey, usize>,
        pair_count: usize,
        execution_seed: bool,
        seed_pins: Option<LifetimeTargetPins>,
    ) -> Result<Self, RuntimeError> {
        if refs.len() != pair_indices.len()
            || refs.keys().any(|key| !pair_indices.contains_key(key))
        {
            return Err(invalid("COW family resume refs and pair indices differ"));
        }
        let mut used = BTreeSet::new();
        for index in pair_indices.values().copied() {
            if index >= pair_count || !used.insert(index) {
                return Err(invalid("COW family resume pair indices are invalid"));
            }
        }
        let available_pair_indices = if execution_seed {
            (0..pair_count)
                .collect::<BTreeSet<_>>()
                .difference(&used)
                .copied()
                .collect()
        } else {
            BTreeSet::new()
        };
        let identity = serve.identity().clone();
        let serve_identity = serve.process_identity();
        let log_path = serve.log_path().to_path_buf();
        Ok(Self {
            registry: Mutex::new(Weak::new()),
            state: Mutex::new(FamilyServeState {
                serve,
                refs,
                pair_indices,
                pair_count,
                available_pair_indices,
                execution_seed,
                seed_keepalive: execution_seed,
                shutdown: false,
                seed_pins,
                held_pins: Vec::new(),
            }),
            identity,
            serve_identity,
            log_path,
        })
    }

    fn for_execution_seed(serve: MemsnapFamilyServe, pins: LifetimeTargetPins) -> Self {
        let pair_count = serve.child_sockets().len();
        let family = Self::new(serve, BTreeMap::new());
        let mut state = lock_unpoisoned(&family.state);
        state.available_pair_indices = (0..pair_count).collect();
        state.execution_seed = true;
        state.seed_keepalive = true;
        state.seed_pins = Some(pins);
        drop(state);
        family
    }

    fn register_registry(&self, registry: &Arc<FamilyRegistryMap>) {
        *lock_unpoisoned(&self.registry) = Arc::downgrade(registry);
    }

    fn unregister_registry(&self) {
        let Some(registry) = lock_unpoisoned(&self.registry).upgrade() else {
            return;
        };
        let mut registry = lock_unpoisoned(&registry);
        if registry
            .get(&self.identity.serve_id)
            .is_some_and(|registered| Arc::as_ptr(registered) == std::ptr::from_ref(self))
        {
            registry.remove(&self.identity.serve_id);
        }
    }

    fn identity(&self) -> &FamilyServeIdentity {
        &self.identity
    }

    fn process_identity(&self) -> ProcessIdentity {
        self.serve_identity
    }

    fn log_path(&self) -> &Path {
        &self.log_path
    }

    fn is_running(&self) -> bool {
        let mut state = lock_unpoisoned(&self.state);
        if state.shutdown {
            return false;
        }
        state.serve.is_running().unwrap_or_default()
    }

    fn activate_adopted(&self) -> Result<(), RuntimeError> {
        lock_unpoisoned(&self.state).serve.activate_adopted()
    }

    fn hold_pins(&self, pins: Vec<LifetimeTargetPins>) {
        if pins.is_empty() {
            return;
        }
        let mut state = lock_unpoisoned(&self.state);
        if state.seed_pins.is_none() {
            state.held_pins.extend(pins);
        }
    }

    fn has_ref(&self, key: &RuntimeKey) -> bool {
        lock_unpoisoned(&self.state).refs.contains_key(key)
    }

    fn pair_index(&self, key: &RuntimeKey) -> Option<usize> {
        let state = lock_unpoisoned(&self.state);
        if let Some(index) = state.pair_indices.get(key).copied() {
            return Some(index);
        }
        let front = state.refs.get(key)?;
        let index = state
            .serve
            .child_sockets()
            .iter()
            .position(|pair| socket_paths_match(&pair.front, front));
        if index.is_none() {
            eprintln!(
                "agentvfs: COW family pair lookup failed for {}: front={} sockets={:?}",
                key.0,
                front.display(),
                state.serve.child_sockets()
            );
        }
        index
    }

    fn pair_topology_for_socket(&self, front: &Path) -> Option<(usize, usize)> {
        let state = lock_unpoisoned(&self.state);
        let key = state
            .refs
            .iter()
            .find(|(_, candidate)| socket_paths_match(candidate, front))?
            .0;
        Some((*state.pair_indices.get(key)?, state.pair_count))
    }

    fn has_available_pair(&self) -> bool {
        let state = lock_unpoisoned(&self.state);
        !state.shutdown && !state.available_pair_indices.is_empty()
    }

    fn reserve_pair(&self, key: RuntimeKey) -> Result<usize, RuntimeError> {
        let mut state = lock_unpoisoned(&self.state);
        if state.shutdown || !state.seed_keepalive {
            return Err(invalid("cannot reserve a pair from a retired seed family"));
        }
        if state.refs.contains_key(&key) || state.pair_indices.contains_key(&key) {
            return Err(invalid("duplicate child pair reservation in family"));
        }
        let index = state
            .available_pair_indices
            .pop_first()
            .ok_or_else(|| invalid("execution family socket pairs exhausted"))?;
        state.pair_indices.insert(key, index);
        Ok(index)
    }

    fn add_ref(&self, key: RuntimeKey, socket: PathBuf) -> Result<(), RuntimeError> {
        let mut state = lock_unpoisoned(&self.state);
        if state.shutdown {
            return Err(invalid("cannot attach a child to a stopped family"));
        }
        if state.execution_seed && !state.pair_indices.contains_key(&key) {
            return Err(invalid("execution child reference has no reserved pair"));
        }
        if state.refs.insert(key, socket).is_some() {
            return Err(invalid("duplicate child reference in family"));
        }
        Ok(())
    }

    fn enable_execution_seed(&self, pins: LifetimeTargetPins) -> Result<(), RuntimeError> {
        let mut state = lock_unpoisoned(&self.state);
        if state.shutdown {
            return Err(invalid("cannot recover an execution seed from a stopped family"));
        }
        if !state.execution_seed {
            let used: BTreeSet<usize> = state.pair_indices.values().copied().collect();
            state.available_pair_indices = (0..state.pair_count)
                .filter(|index| !used.contains(index))
                .collect();
            state.execution_seed = true;
        }
        state.seed_keepalive = true;
        state.seed_pins = Some(pins);
        Ok(())
    }

    fn retire_seed(&self) {
        let mut state = lock_unpoisoned(&self.state);
        state.seed_keepalive = false;
        state.available_pair_indices.clear();
    }

    fn serve_handle(&self) -> ProcessHandle {
        lock_unpoisoned(&self.state).serve.handle()
    }

    fn held_owner_paths(&self) -> Vec<PathBuf> {
        let state = lock_unpoisoned(&self.state);
        state
            .seed_pins
            .iter()
            .chain(state.held_pins.iter())
            .map(|pins| pins.owner_path().to_path_buf())
            .collect()
    }

    fn cleanup_socket_pair(front: Option<PathBuf>) {
        let Some(front) = front else {
            return;
        };
        let backend = front.with_file_name(SERVE_BACKEND_SOCKET_NAME);
        let _ = remove_socket_file(&front);
        let _ = remove_socket_file(&backend);
    }

    fn cleanup_socket_pairs(refs: &BTreeMap<RuntimeKey, PathBuf>) {
        for front in refs.values() {
            Self::cleanup_socket_pair(Some(front.clone()));
        }
    }

    fn release_child(&self, key: &RuntimeKey) -> Result<bool, RuntimeError> {
        let mut state = lock_unpoisoned(&self.state);
        let removed = state.refs.remove(key);
        if let Some(index) = state.pair_indices.remove(key) {
            if state.seed_keepalive {
                state.available_pair_indices.insert(index);
            }
        }
        Self::cleanup_socket_pair(removed);
        if !state.refs.is_empty() || !state.pair_indices.is_empty() || state.seed_keepalive {
            return Ok(false);
        }
        if state.shutdown {
            let pins = std::mem::take(&mut state.held_pins);
            drop(pins);
            drop(state.seed_pins.take());
            drop(state);
            self.unregister_registry();
            return Ok(true);
        }
        match state.serve.shutdown() {
            Ok(_) => {
                state.shutdown = true;
                let pins = std::mem::take(&mut state.held_pins);
                drop(pins);
                drop(state.seed_pins.take());
                drop(state);
                self.unregister_registry();
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }

    /// Retry shutdown for an unreferenced family. Returns `Ok(true)` when
    /// the serve is confirmed reaped (or was already shut down), `Ok(false)`
    /// while children still reference it or a storage seed retains it.
    fn release_unreferenced(&self) -> Result<bool, RuntimeError> {
        let mut state = lock_unpoisoned(&self.state);
        if !state.refs.is_empty() || !state.pair_indices.is_empty() || state.seed_keepalive {
            return Ok(false);
        }
        if state.shutdown {
            let pins = std::mem::take(&mut state.held_pins);
            drop(pins);
            drop(state.seed_pins.take());
            drop(state);
            self.unregister_registry();
            return Ok(true);
        }
        match state.serve.shutdown() {
            Ok(_) => {
                state.shutdown = true;
                let pins = std::mem::take(&mut state.held_pins);
                drop(pins);
                drop(state.seed_pins.take());
                drop(state);
                self.unregister_registry();
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }

    fn shutdown(&self) {
        let mut state = lock_unpoisoned(&self.state);
        if !state.serve.is_armed() {
            return;
        }
        state.seed_keepalive = false;
        state.available_pair_indices.clear();
        let refs = std::mem::take(&mut state.refs);
        if state.shutdown {
            let pins = std::mem::take(&mut state.held_pins);
            drop(pins);
            drop(state.seed_pins.take());
            drop(state);
            self.unregister_registry();
            return;
        }
        match state.serve.shutdown() {
            Ok(_) => {
                Self::cleanup_socket_pairs(&refs);
                state.shutdown = true;
                let pins = std::mem::take(&mut state.held_pins);
                drop(pins);
                drop(state.seed_pins.take());
                drop(state);
                self.unregister_registry();
            }
            Err(error) => {
                state.refs = refs;
                eprintln!(
                    "agentvfs: family serve {} shutdown failed during backend teardown: {error}; retaining pin protection",
                    self.identity.serve_id
                );
                let _ = state.serve.kill(5_000);
                let pins = std::mem::take(&mut state.held_pins);
                for pins in pins {
                    std::mem::forget(pins);
                }
                if let Some(pins) = state.seed_pins.take() {
                    std::mem::forget(pins);
                }
            }
        }
    }
}

impl Drop for FamilyRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct PreparedFc {
    supervisor: ProcessSupervisor,
    fc_handle: ProcessHandle,
    fifo: File,
    fifo_path: PathBuf,
    guest_log: PathBuf,
    fc_log: PathBuf,
    fc_api_socket: PathBuf,
    vhost_socket: PathBuf,
    claimed_slot_dir: Option<PathBuf>,
    pool_id: Option<String>,
}

struct PrepareFcFailure {
    error: RuntimeError,
    cleanup_unconfirmed: bool,
}

impl From<RuntimeError> for PrepareFcFailure {
    fn from(error: RuntimeError) -> Self {
        Self {
            error,
            cleanup_unconfirmed: false,
        }
    }
}

struct ForkChildLoad {
    runtime: SandboxRuntime,
    timings: ForkChildTimings,
}

enum PrecreatedChild {
    Execution(Box<SandboxRuntime>),
    Legacy(Option<LifetimeTargetPins>),
}

struct ExecutionParentTemplate {
    owner: SandboxHandle,
    state_dir: PathBuf,
    vmstate: PathBuf,
    quiesce: Option<PathBuf>,
    checkpoint: LandedForkCheckpoint,
    family: Option<Arc<FamilyRuntime>>,
    seed_pairs: Vec<ChildSocketPair>,
}

struct ForkChildAttempt {
    result: Result<ForkChildLoad, RuntimeError>,
    load_us: u64,
    timings: ForkChildTimings,
}

struct SharedStorage {
    _objects: ObjectStore,
    _memory_layers: Vec<MemStore>,
}

impl SharedStorage {
    fn open(config: &RuntimeConfigV1, parent_layers: &[PathBuf]) -> Result<Self, RuntimeError> {
        Ok(Self {
            _objects: open_object_store_read_only_layered(&config.store, parent_layers)?,
            _memory_layers: open_memory_layers_read_only_cfg(&config.store, parent_layers)?,
        })
    }
}

struct StorageSeed {
    owner: SandboxHandle,
    store: PathBuf,
    parent_layers: Vec<PathBuf>,
    template: ForkTemplate,
    pins: Option<LifetimeTargetPins>,
    build_us: u64,
    _shared: Arc<SharedStorage>,
    state_dir: PathBuf,
    owner_dir: PathBuf,
    prewarm_family: Option<MemsnapFamilyServe>,
    prewarm_pairs: Vec<ChildSocketPair>,
    prewarm_ready: bool,
    prewarm_cleanup_uncertain: bool,
    execution_family: Option<Arc<FamilyRuntime>>,
    vmstate: PathBuf,
    quiesce: Option<PathBuf>,
}

impl Drop for StorageSeed {
    fn drop(&mut self) {
        self.retire_execution_family();
        self.retire_prewarm();
    }
}

const PREWARM_FAMILY_CHILDREN: usize = 8;

fn seed_family_topology(
    config: &RuntimeConfigV1,
    manifest: Hash,
    pair_count: usize,
) -> Result<(Vec<SandboxHandle>, Vec<ChildSocketPair>), RuntimeError> {
    let children = (1..=pair_count)
        .map(|index| {
            Ok(SandboxHandle {
                sandbox_id: crate::sandbox_runtime::SandboxId::new(format!("seed-child-{index}"))?,
                generation: 1,
            })
        })
        .collect::<Result<Vec<_>, RuntimeError>>()?;
    let seed_dir = config
        .sandbox_dir
        .join(format!("fs-{}", &hash_to_hex(&manifest)[..16]));
    let pairs = (0..pair_count)
        .map(|index| ChildSocketPair::for_socket_dir(&seed_dir.join(format!("c{index}"))))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((children, pairs))
}

fn prewarm_family_for_seed(
    cow_template: Option<Arc<CowTemplate>>,
    config: &RuntimeConfigV1,
    parent_layers: &[PathBuf],
    parent: &SandboxHandle,
    op_id: &OperationId,
    state_dir: &Path,
    template: &ForkTemplate,
) -> Result<(Option<MemsnapFamilyServe>, Vec<ChildSocketPair>, bool, bool), RuntimeError> {
    if config.fork_serve != ForkServeMode::Family {
        return Ok((None, Vec::new(), false, false));
    }
    let op_id = OperationId::new(format!(
        "seed-{}",
        blake3::hash(op_id.as_str().as_bytes()).to_hex()
    ))?;
    let (children, child_pairs) = seed_family_topology(
        config,
        template.checkpoint().manifest(),
        PREWARM_FAMILY_CHILDREN,
    )?;
    let checkpoint = template.checkpoint().checkpoint().clone();
    let committed = vec![checkpoint];
    let plan = plan_fork_family(&ForkFamilyRequest {
        op_id: &op_id,
        parent,
        store: &config.store,
        parent_stores: parent_layers,
        state: SandboxState::Running,
        capture_mode: CaptureMode::LiveDeferred,
        pending: None,
        committed_checkpoints: &committed,
        boundaries_blocked: false,
        busy: false,
        checkpoint: template.checkpoint(),
        children: &children,
        child_socket_pairs: &child_pairs,
    })?;
    let family_log = config
        .sandbox_dir
        .join(format!("fork-{}", plan.identity.serve_id))
        .join(FAMILY_SERVE_LOG_FILE);
    let family_config = FamilyServeConfig::from_runtime_limits(
        resolve_memsnap_binary(config)?,
        family_log.clone(),
        &config.timeouts,
        &config.kill_escalation,
    )
    .with_working_dir(config.sandbox_dir.clone());
    let family_config = if let Some(cow_template) = cow_template {
        family_config.with_cow_template(cow_template)
    } else {
        family_config
    };
    let mut spawned_identity = None;
    let spawned = MemsnapFamilyServe::spawn_with_post_spawn_prevalidated(
        &plan,
        family_config,
        |serve_handle| {
            spawned_identity = Some(serve_handle.identity);
            persist_seed_serve(
                parent,
                state_dir,
                serve_handle,
                child_pairs[0].front.clone(),
                &plan.identity.serve_id,
                &family_log,
                ProcessStateStatus::Starting,
                template.checkpoint().checkpoint(),
                child_pairs.len(),
                false,
            )
        },
    );
    match spawned {
        Ok(serve) => {
            let ready = match persist_seed_serve(
                parent,
                state_dir,
                serve.handle(),
                child_pairs[0].front.clone(),
                &plan.identity.serve_id,
                &family_log,
                ProcessStateStatus::Running,
                template.checkpoint().checkpoint(),
                child_pairs.len(),
                false,
            ) {
                Ok(()) => true,
                Err(error) => {
                    eprintln!("agentvfs: failed to mark storage seed serve ready: {error}");
                    false
                }
            };
            Ok((Some(serve), child_pairs, ready, false))
        }
        Err(failure) => {
            let FamilyServeSpawnFailure {
                error,
                cleanup_confirmed,
                cleanup_error,
                serve,
            } = *failure;
            if serve.is_some() || !cleanup_confirmed {
                eprintln!(
                    "agentvfs: storage seed serve retained after spawn failure: {error}; cleanup_confirmed={cleanup_confirmed}; cleanup_error={cleanup_error:?}"
                );
                if let Some(partial) = serve.as_ref() {
                    if let Err(persist_error) = persist_seed_serve(
                        parent,
                        state_dir,
                        partial.handle(),
                        child_pairs[0].front.clone(),
                        &plan.identity.serve_id,
                        &family_log,
                        ProcessStateStatus::Starting,
                template.checkpoint().checkpoint(),
                child_pairs.len(),
                false,
                    ) {
                        eprintln!(
                            "agentvfs: failed to persist retained seed serve: {persist_error}"
                        );
                    }
                }
                Ok((serve, child_pairs, false, true))
            } else {
                if let Some(identity) = spawned_identity {
                    remove_process_record(state_dir, SEED_SERVE_PROCESS_KEY, identity)?;
                }
                Err(error)
            }
        }
    }
}

impl StorageSeed {
    fn retire_execution_family(&mut self) {
        let Some(family) = self.execution_family.take() else {
            return;
        };
        let identity = family.process_identity();
        family.retire_seed();
        match family.release_unreferenced() {
            Ok(true) => {
                if let Err(error) =
                    remove_process_record(&self.state_dir, SEED_SERVE_PROCESS_KEY, identity)
                {
                    eprintln!(
                        "agentvfs: failed to remove retired execution family record: {error}"
                    );
                }
            }
            Ok(false) => {}
            Err(error) => {
                eprintln!(
                    "agentvfs: execution family shutdown was not confirmed; its own pin remains available for retry: {error}"
                );
            }
        }
    }

    fn retire_prewarm(&mut self) {
        self.prewarm_ready = false;
        if self
            .prewarm_family
            .as_ref()
            .is_some_and(|family| !family.is_armed())
        {
            self.prewarm_family.take();
            return;
        }
        if let Some(mut family) = self.prewarm_family.take() {
            let identity = family.process_identity();
            match family.shutdown() {
                Ok(_) => {
                    if let Err(error) =
                        remove_process_record(&self.state_dir, SEED_SERVE_PROCESS_KEY, identity)
                    {
                        eprintln!("agentvfs: failed to remove retired seed serve record: {error}");
                    }
                }
                Err(error) => {
                    eprintln!(
                        "agentvfs: seed serve shutdown was not confirmed; retaining its record and pins: {error}"
                    );
                    self.prewarm_cleanup_uncertain = true;
                }
            }
        }
        if self.prewarm_cleanup_uncertain {
            if let Some(pins) = self.pins.take() {
                std::mem::forget(pins);
            }
            self.prewarm_cleanup_uncertain = false;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare(
        shared: Arc<SharedStorage>,
        config: &RuntimeConfigV1,
        parent_layers: &[PathBuf],
        parent: &SandboxHandle,
        op_id: &OperationId,
        state_dir: &Path,
        commit: Hash,
        record: &PendingCheckpointRecord,
        runtime_compat: &RuntimeCompat,
    ) -> Result<Self, RuntimeError> {
        let cow_template = if config.mem.is_cow() {
            let layers = open_memory_layers_read_only_cfg(&config.store, parent_layers)?;
            let (primary, parents) = layers
                .split_first()
                .ok_or_else(|| invalid("COW seed requires a primary memory store"))?;
            Some(Arc::new(
                CowTemplate::build(primary, parents, &record.manifest)
                    .map_err(|error| invalid(format!("build COW seed template: {error}")))?,
            ))
        } else {
            None
        };
        let checkpoint = CheckpointRef {
            commit,
            manifest: Some(record.manifest),
            generation: parent.generation,
        };
        let pins = LifetimeTargetPins::acquire(
            config,
            parent_layers,
            "seed",
            checkpoint.commit,
            record.manifest,
        )?;
        let (manifest_version, manifest_parent) = match record.shape {
            PendingManifestShape::RootDense | PendingManifestShape::DiffDenseFlatten => {
                (crate::memsnap::MANIFEST_VERSION_FC, None)
            }
            PendingManifestShape::DiffSparse { parent } => {
                (crate::memsnap::MANIFEST_VERSION_FC_SPARSE, Some(parent))
            }
        };
        let head = crate::memsnap::ManifestHead {
            version: manifest_version,
            depth: record.manifest_depth,
            parent: manifest_parent,
            tail_hash: record.tail_hash,
            fs_root: record.tree,
            branch: config.branch.clone(),
            page_count: record.mem_size / crate::memsnap::PAGE_SIZE,
            block_count: 1,
        };
        let template =
            ForkTemplate::from_published(checkpoint, record.tree, head, runtime_compat.clone())?;
        let _shared = shared;
        let (prewarm_family, prewarm_pairs, prewarm_ready, prewarm_cleanup_uncertain) =
            prewarm_family_for_seed(
                cow_template,
                config,
                parent_layers,
                parent,
                op_id,
                state_dir,
                &template,
            )?;
        Ok(Self {
            owner: parent.clone(),
            store: config.store.clone(),
            parent_layers: parent_layers.to_vec(),
            template,
            pins: Some(pins),
            build_us: 0,
            _shared,
            state_dir: state_dir.to_path_buf(),
            owner_dir: config.sandbox_dir.clone(),
            prewarm_family,
            prewarm_pairs,
            prewarm_ready,
            prewarm_cleanup_uncertain,
            execution_family: None,
            vmstate: canonical_vmstate_path(config, &record.manifest),
            quiesce: quiesce_sidecar_path(config, &record.manifest)
                .exists()
                .then(|| quiesce_sidecar_path(config, &record.manifest)),
        })
    }

    fn checkpoint_for(
        &self,
        config: &RuntimeConfigV1,
        parent_layers: &[PathBuf],
        checkpoint: &CheckpointRef,
    ) -> Option<LandedForkCheckpoint> {
        if self.store != config.store
            || self.parent_layers != parent_layers
            || self.template.checkpoint().checkpoint().commit != checkpoint.commit
            || self.template.checkpoint().checkpoint().manifest != checkpoint.manifest
            || self.template.checkpoint().checkpoint().generation != checkpoint.generation
            || !self
                .pins
                .as_ref()
                .is_some_and(LifetimeTargetPins::is_intact)
        {
            return None;
        }
        Some(self.template.checkpoint().clone())
    }

    fn take_prewarmed_family(
        &mut self,
        config: &RuntimeConfigV1,
        parent_layers: &[PathBuf],
        checkpoint: &CheckpointRef,
        child_count: usize,
    ) -> Option<(MemsnapFamilyServe, Vec<ChildSocketPair>)> {
        if config.fork_serve != ForkServeMode::Family
            || child_count > self.prewarm_pairs.len()
            || !self.prewarm_ready
            || self
                .checkpoint_for(config, parent_layers, checkpoint)
                .is_none()
        {
            return None;
        }
        let running = match self.prewarm_family.as_mut() {
            Some(family) => family.is_running().unwrap_or(false),
            None => return None,
        };
        if !running {
            self.retire_prewarm();
            return None;
        }
        let family = self.prewarm_family.take()?;
        self.prewarm_ready = false;
        let pairs = self.prewarm_pairs[..child_count].to_vec();
        self.prewarm_pairs.clear();
        Some((family, pairs))
    }

    fn claim_execution_family(
        &mut self,
        config: &RuntimeConfigV1,
        parent_layers: &[PathBuf],
        checkpoint: &CheckpointRef,
    ) -> Option<Arc<FamilyRuntime>> {
        if config.fork_serve != ForkServeMode::Family
            || parent_layers.len() != self.parent_layers.len() + 1
            || parent_layers[1..] != self.parent_layers
            || self.template.checkpoint().checkpoint().commit != checkpoint.commit
            || self.template.checkpoint().checkpoint().manifest != checkpoint.manifest
            || self.template.checkpoint().checkpoint().generation != checkpoint.generation
            || !self
                .pins
                .as_ref()
                .is_some_and(LifetimeTargetPins::is_intact)
            || self.prewarm_pairs.is_empty()
        {
            return None;
        }
        if self.execution_family.is_none() {
            if !self.prewarm_ready || !self.prewarm_family.as_mut()?.is_running().ok()? {
                return None;
            }
            let mut pin_config = config.clone();
            pin_config.store = self.store.clone();
            pin_config.sandbox_dir = self.owner_dir.clone();
            let pins = LifetimeTargetPins::acquire(
                &pin_config,
                &self.parent_layers,
                "family-seed",
                checkpoint.commit,
                checkpoint.manifest?,
            )
            .ok()?;
            let serve = self.prewarm_family.take()?;
            self.prewarm_ready = false;
            self.execution_family = Some(Arc::new(FamilyRuntime::for_execution_seed(serve, pins)));
        }
        let family = self.execution_family.as_ref()?.clone();
        if !family.is_running() {
            self.retire_execution_family();
            return None;
        }
        family.has_available_pair().then_some(family)
    }
}

struct SeedBuild {
    checkpoint: CheckpointRef,
    store: PathBuf,
    parent_layers: Vec<PathBuf>,
    handle: Option<std::thread::JoinHandle<Result<StorageSeed, RuntimeError>>>,
}

impl Drop for SeedBuild {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct SandboxRuntime {
    supervisor: ProcessSupervisor,
    nydusd: Option<ProcessHandle>,
    firecracker: Option<ProcessHandle>,
    serve: Option<ProcessHandle>,
    fifo: Option<File>,
    guest_reader: GuestLogReader,
    started: bool,
    snapshot_loaded: bool,
    rollback_seq: u64,
    capture_seq: u64,
    vm_paused: bool,
    retained_capture: Option<RetainedLiveCapture>,
    serve_sockets: Option<(PathBuf, PathBuf)>,
    cow: Option<CowChildExport>,
    memory_base: Option<CheckpointMemoryBase>,
    storage_seed: Option<StorageSeed>,
    seed_build: Option<SeedBuild>,
    parked_boundary: Option<ParkedBoundary>,
    claimed_parked_seqs: BTreeSet<u64>,
    fifo_path: PathBuf,
    vhost_socket: PathBuf,
    /// Effective Firecracker API Unix socket for this runtime: the default
    /// `paths.firecracker_api_socket` for a cold-spawned FC, or the claimed
    /// warm-pool slot's API socket after a pool claim. Every FC API call
    /// (load, pause/resume fences, dirty/prefault, checkpoint, records) must
    /// use this path rather than `paths.firecracker_api_socket`.
    fc_api_socket: PathBuf,
    guest_log: PathBuf,
    fc_log: PathBuf,
    claimed_slot_dir: Option<PathBuf>,
    pool_id: Option<String>,
    family: Option<Arc<FamilyRuntime>>,
    family_serve_socket: Option<PathBuf>,
    /// Exact-target closure pins held on every store layer for this
    /// runtime's lifetime. They stay live-locked (and their ownership
    /// sidecar stays on disk) until every direct process and any shared
    /// family serve are confirmed reaped; a kill timeout reinserts the
    /// runtime with its pins retained for retry, and a crash leaves stale
    /// pins cleanable from their recorded ownership sidecars.
    target_pins: Option<LifetimeTargetPins>,
    execution_intent: Option<CheckpointRef>,
}

fn fc_record_extra_json(
    fifo_path: &Path,
    guest_log: &Path,
    fc_log: &Path,
    vhost_socket: &Path,
    fc_api_socket: &Path,
    claimed_slot_dir: Option<&Path>,
    pool_id: Option<&str>,
) -> Value {
    let mut extra = json!({
        "fifo": path_string(fifo_path),
        "guest_log": path_string(guest_log),
        "fc_log": path_string(fc_log),
        "vhost_socket": path_string(vhost_socket),
        "fc_api_socket": path_string(fc_api_socket),
        "pooled": claimed_slot_dir.is_some(),
    });
    if let Some(slot_dir) = claimed_slot_dir {
        extra["claimed_slot_dir"] = json!(path_string(slot_dir));
    }
    if let Some(pool_id) = pool_id {
        extra["pool_id"] = json!(pool_id);
    }
    extra
}

impl SandboxRuntime {
    fn new(
        guest_log: PathBuf,
        vhost_socket: PathBuf,
        fc_api_socket: PathBuf,
        fc_log: PathBuf,
        fifo_path: PathBuf,
    ) -> Self {
        Self {
            supervisor: ProcessSupervisor::new(),
            nydusd: None,
            firecracker: None,
            serve: None,
            fifo: None,
            guest_reader: GuestLogReader::new(guest_log.clone()),
            started: false,
            snapshot_loaded: false,
            rollback_seq: 0,
            capture_seq: 0,
            vm_paused: false,
            retained_capture: None,
            serve_sockets: None,
            cow: None,
            memory_base: None,
            storage_seed: None,
            seed_build: None,
            parked_boundary: None,
            claimed_parked_seqs: BTreeSet::new(),
            fifo_path,
            vhost_socket,
            fc_api_socket,
            guest_log,
            fc_log,
            claimed_slot_dir: None,
            pool_id: None,
            family: None,
            family_serve_socket: None,
            target_pins: None,
            execution_intent: None,
        }
    }

    fn from_prepared(prepared: PreparedFc) -> Self {
        let mut runtime = Self::new(
            prepared.guest_log,
            prepared.vhost_socket,
            prepared.fc_api_socket.clone(),
            prepared.fc_log,
            prepared.fifo_path,
        );
        runtime.supervisor = prepared.supervisor;
        runtime.firecracker = Some(prepared.fc_handle);
        runtime.fifo = Some(prepared.fifo);
        runtime.claimed_slot_dir = prepared.claimed_slot_dir;
        runtime.pool_id = prepared.pool_id;
        runtime
    }

    fn join_seed_build(&mut self) {
        let Some(mut build) = self.seed_build.take() else {
            return;
        };
        match build
            .handle
            .take()
            .expect("seed build handle present")
            .join()
        {
            Ok(Ok(seed)) => self.storage_seed = Some(seed),
            Ok(Err(error)) => {
                eprintln!(
                    "agentvfs: background storage seed preparation failed for commit {}: {error}; fork will revalidate",
                    hash_to_hex(&build.checkpoint.commit)
                );
            }
            Err(_) => {
                eprintln!(
                    "agentvfs: background storage seed preparation panicked for commit {}; fork will revalidate",
                    hash_to_hex(&build.checkpoint.commit)
                );
            }
        }
    }

    fn checkpoint_for(
        &mut self,
        config: &RuntimeConfigV1,
        parent_layers: &[PathBuf],
        checkpoint: &CheckpointRef,
    ) -> (Option<LandedForkCheckpoint>, u64, u64) {
        if let Some(seed) = self.storage_seed.as_ref() {
            if let Some(checkpoint) = seed.checkpoint_for(config, parent_layers, checkpoint) {
                return (Some(checkpoint), 0, seed.build_us);
            }
        }
        let matches_pending = self.seed_build.as_ref().is_some_and(|build| {
            build.store == config.store
                && build.parent_layers == parent_layers
                && build.checkpoint.commit == checkpoint.commit
                && build.checkpoint.manifest == checkpoint.manifest
                && build.checkpoint.generation == checkpoint.generation
        });
        if !matches_pending {
            return (None, 0, 0);
        }
        let started = Instant::now();
        self.join_seed_build();
        let wait_us = elapsed_us(started).max(1);
        let checkpoint = self
            .storage_seed
            .as_ref()
            .and_then(|seed| seed.checkpoint_for(config, parent_layers, checkpoint));
        let build_us = self.storage_seed.as_ref().map_or(0, |seed| seed.build_us);
        (checkpoint, wait_us, build_us)
    }

    fn effective_paths(&self, paths: &SandboxPaths) -> SandboxPaths {
        let mut effective = paths.clone();
        effective.vhost_socket = self.vhost_socket.clone();
        effective.firecracker_api_socket = self.fc_api_socket.clone();
        effective
    }

    fn fc_record_extra(&self) -> Value {
        fc_record_extra_json(
            &self.fifo_path,
            &self.guest_log,
            &self.fc_log,
            &self.vhost_socket,
            &self.fc_api_socket,
            self.claimed_slot_dir.as_deref(),
            self.pool_id.as_deref(),
        )
    }

    fn mark_parked_boundary_used(&mut self, seq: u64) {
        self.claimed_parked_seqs.insert(seq);
        if let Some(boundary) = self.parked_boundary.as_mut() {
            if boundary.seq == seq {
                boundary.consumed = true;
                boundary.released = true;
            }
        }
    }

    fn ensure_alive(&mut self, handle: ProcessHandle) -> Result<(), RuntimeError> {
        match self.supervisor.reap(handle).map_err(RuntimeError::from)? {
            None => Ok(()),
            Some(exit) => Err(RuntimeError::ChildExited {
                child: u64::from(handle.identity.pid),
                status: exit.status_code(),
            }),
        }
    }

    fn ensure_firecracker_alive(&mut self) -> Result<(), RuntimeError> {
        let handle = self
            .firecracker
            .ok_or_else(|| invalid("firecracker process is not running"))?;
        self.ensure_alive(handle)
    }

    fn write_guest_line(&mut self, line: &str, timeout_ms: u64) -> Result<(), RuntimeError> {
        let fifo = self
            .fifo
            .as_mut()
            .ok_or_else(|| RuntimeError::GuestQuiesceFailed {
                detail: "guest serial FIFO is not open".into(),
            })?;
        let mut payload = line.as_bytes().to_vec();
        payload.push(b'\n');
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
        let mut written = 0usize;
        while written < payload.len() {
            match fifo.write(&payload[written..]) {
                Ok(0) => {
                    return Err(RuntimeError::GuestQuiesceFailed {
                        detail: format!("guest serial FIFO closed while writing {line:?}"),
                    })
                }
                Ok(count) => written += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(RuntimeError::GuestQuiesceFailed {
                            detail: format!("guest serial FIFO blocked writing {line:?}"),
                        });
                    }
                    std::thread::sleep((deadline - now).min(Duration::from_millis(5)));
                }
                Err(error) => {
                    return Err(RuntimeError::GuestQuiesceFailed {
                        detail: format!("guest serial FIFO write failed: {error}"),
                    })
                }
            }
        }
        Ok(())
    }

    fn drain_guest(&mut self, seq: u64, timeout_ms: u64) -> Result<(), RuntimeError> {
        self.write_guest_line(&format!("DRAIN {seq}"), timeout_ms.min(5_000))?;
        self.wait_guest_drain(seq, timeout_ms)
    }

    fn wait_guest_drain(&mut self, seq: u64, timeout_ms: u64) -> Result<(), RuntimeError> {
        if self.guest_reader.watcher.is_none() {
            self.guest_reader.watcher = GuestLogWatcher::new(&self.guest_reader.path).ok();
        }
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
        loop {
            self.ensure_firecracker_alive()?;
            let lines = self.guest_reader.poll_lines()?;
            for line in lines {
                if line.contains(RBDRAIN_WATCHDOG_MARKER) {
                    return Err(RuntimeError::GuestQuiesceFailed {
                        detail: format!(
                            "guest drain watchdog fired before ack for seq {seq}: {line}"
                        ),
                    });
                }
                if line_matches_marker_seq(&line, RBDRAIN_SYNCED_MARKER, seq) {
                    return Ok(());
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(RuntimeError::GuestQuiesceFailed {
                    detail: format!(
                        "guest did not acknowledge RBDRAIN_SYNCED seq={seq} within {timeout_ms}ms"
                    ),
                });
            }
            wait_for_guest_log_event(
                self.guest_reader.watcher.as_ref(),
                &self.guest_reader.path,
                deadline - now,
            )?;
        }
    }

    fn release_guest_go(
        &mut self,
        seq: u64,
        line: &str,
        timeout_ms: u64,
    ) -> Result<(), RuntimeError> {
        self.write_guest_line(line, timeout_ms.min(5_000))?;
        if self.guest_reader.watcher.is_none() {
            self.guest_reader.watcher = GuestLogWatcher::new(&self.guest_reader.path).ok();
        }
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
        loop {
            self.ensure_firecracker_alive()?;
            let lines = self.guest_reader.poll_lines()?;
            for line in lines {
                if line_matches_watchdog_seq(&line, seq) {
                    return Err(RuntimeError::GuestQuiesceFailed {
                        detail: format!(
                            "guest drain watchdog fired inside the ack->GO window for seq {seq}: {line}"
                        ),
                    });
                }
                if line_matches_marker_seq(&line, GUEST_GO_BAD_MARKER, seq) {
                    return Err(RuntimeError::GuestQuiesceFailed {
                        detail: format!("guest rejected GO for seq {seq}: {line}"),
                    });
                }
                if line_matches_marker_seq(&line, GUEST_GO_ACK_MARKER, seq) {
                    return Ok(());
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(RuntimeError::GuestQuiesceFailed {
                    detail: format!("guest did not acknowledge GO seq={seq} within {timeout_ms}ms"),
                });
            }
            wait_for_guest_log_event(
                self.guest_reader.watcher.as_ref(),
                &self.guest_reader.path,
                deadline - now,
            )?;
        }
    }

    fn go_guest(&mut self, seq: u64, timeout_ms: u64) -> Result<(), RuntimeError> {
        self.release_guest_go(seq, &format!("GO {seq} - lin:inplace{seq}"), timeout_ms)
    }

    fn activate_adopted(&mut self) -> Result<(), RuntimeError> {
        for handle in [self.firecracker, self.nydusd, self.serve]
            .into_iter()
            .flatten()
        {
            self.supervisor.activate_adopted(handle)?;
        }
        if let Some(family) = &self.family {
            family.activate_adopted()?;
        }
        if let Some(seed) = &mut self.storage_seed {
            if let Some(family) = &mut seed.prewarm_family {
                family.activate_adopted()?;
            }
            if let Some(family) = &seed.execution_family {
                family.activate_adopted()?;
            }
        }
        Ok(())
    }

    fn process_records(
        &mut self,
        paths: &SandboxPaths,
    ) -> Result<(bool, Vec<ProcessRecord>), RuntimeError> {
        let nydusd_reap = match self.nydusd {
            Some(handle) => self.supervisor.reap(handle).map_err(RuntimeError::from)?,
            None => None,
        };
        let nydusd_alive = self.nydusd.is_some() && nydusd_reap.is_none();
        let firecracker_reap = match self.firecracker {
            Some(handle) => self.supervisor.reap(handle).map_err(RuntimeError::from)?,
            None => None,
        };
        let firecracker_alive = self.firecracker.is_some() && firecracker_reap.is_none();
        let serve_reap = match self.serve {
            Some(handle) => self.supervisor.reap(handle).map_err(RuntimeError::from)?,
            None => None,
        };
        let serve_alive = self.serve.is_some() && serve_reap.is_none();
        let family_alive = self
            .family
            .as_ref()
            .map(|family| family.is_running())
            .unwrap_or(true);
        let mut records = Vec::new();
        if let Some(handle) = self.nydusd {
            records.push(
                ProcessRecord::new(
                    "nydusd",
                    "nydusd",
                    if nydusd_alive {
                        ProcessStateStatus::Running
                    } else {
                        ProcessStateStatus::Exited
                    },
                )
                .with_identity(handle.identity)
                .with_socket(self.vhost_socket.clone()),
            );
        }
        if let Some(handle) = self.firecracker {
            let mut extra = self.fc_record_extra();
            extra["execution_preparing"] =
                json!(self.execution_intent.is_some() && !self.started);
            records.push(
                ProcessRecord::new(
                    "firecracker",
                    "firecracker",
                    if firecracker_alive {
                        ProcessStateStatus::Running
                    } else {
                        ProcessStateStatus::Exited
                    },
                )
                .with_identity(handle.identity)
                .with_socket(self.fc_api_socket.clone())
                .with_extra(extra),
            );
        }
        if let Some(handle) = self.serve {
            let socket = self
                .serve_sockets
                .as_ref()
                .map(|(front, _)| front.clone())
                .unwrap_or_else(|| serve_socket_paths(paths).0);
            records.push(
                ProcessRecord::new(
                    "serve",
                    "serve",
                    if serve_alive {
                        ProcessStateStatus::Running
                    } else {
                        ProcessStateStatus::Exited
                    },
                )
                .with_identity(handle.identity)
                .with_socket(socket),
            );
        }
        if let Some(family) = &self.family {
            let socket = self
                .family_serve_socket
                .clone()
                .unwrap_or_else(|| serve_socket_paths(paths).0);
            let (pair_index, pair_count) = family
                .pair_topology_for_socket(&socket)
                .ok_or_else(|| invalid("family serve socket has no registered pair topology"))?;
            records.push(
                ProcessRecord::new(
                    "serve",
                    "serve",
                    if family_alive {
                        ProcessStateStatus::Running
                    } else {
                        ProcessStateStatus::Exited
                    },
                )
                .with_identity(family.process_identity())
                .with_socket(socket)
                .with_extra(json!({
                    "family_serve_id": family.identity().serve_id,
                    "family_manifest": hash_to_hex(&family.identity().manifest),
                    "log": path_string(family.log_path()),
                    "pair_index": pair_index,
                    "pair_count": pair_count,
                })),
            );
        }
        let serve_ok = (self.serve.is_none() || serve_alive) && family_alive;
        let intent_ready = self.execution_intent.is_some()
            && !self.started
            && nydusd_alive
            && (self.firecracker.is_none() || firecracker_alive)
            && self
                .target_pins
                .as_ref()
                .is_some_and(LifetimeTargetPins::is_intact);
        let processes_running = if self.execution_intent.is_some() && !self.started {
            intent_ready && serve_ok
        } else {
            nydusd_alive && serve_ok && (!self.started || firecracker_alive)
        };
        Ok((processes_running, records))
    }
}

// ---------------------------------------------------------------------------
// Filesystem, process-state and writer.lock helpers
// ---------------------------------------------------------------------------

fn cleanup_stale_sockets_for_create(paths: &SandboxPaths) -> Result<(), RuntimeError> {
    let (serve_front, serve_backend) = serve_socket_paths(paths);
    for path in [
        &paths.vhost_socket,
        &paths.nydusd_api_socket,
        &paths.firecracker_api_socket,
        &serve_front,
        &serve_backend,
    ] {
        validate_socket_path(path).map_err(RuntimeError::from)?;
        match probe_unix_socket(path).map_err(RuntimeError::from)? {
            SocketProbe::Absent => {}
            SocketProbe::Stale => {
                clear_stale_socket(path).map_err(RuntimeError::from)?;
            }
            SocketProbe::Live => {
                return Err(invalid(format!(
                    "socket {} is live; refusing to create a second endpoint",
                    path.display()
                )))
            }
            SocketProbe::NotSocket { reason } => {
                return Err(invalid(format!(
                    "socket path {} is not a Unix socket: {reason}",
                    path.display()
                )))
            }
        }
    }
    Ok(())
}

fn remove_socket_file(path: &Path) -> Result<(), RuntimeError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_socket() {
                return Err(invalid(format!(
                    "refusing to remove non-socket {}",
                    path.display()
                )));
            }
            match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(state_io(path, "remove socket", error)),
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(state_io(path, "stat socket", error)),
    }
}

fn remove_fifo_file(path: &Path) -> Result<(), RuntimeError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            let is_fifo = if metadata.file_type().is_symlink() {
                fs::metadata(path)
                    .map_err(|error| state_io(path, "resolve fifo link", error))?
                    .file_type()
                    .is_fifo()
            } else {
                metadata.file_type().is_fifo()
            };
            if !is_fifo {
                return Err(invalid(format!(
                    "refusing to remove non-FIFO {}",
                    path.display()
                )));
            }
            match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(state_io(path, "remove fifo", error)),
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(state_io(path, "stat fifo", error)),
    }
}

fn cleanup_sandbox_files(
    paths: &SandboxPaths,
    media: &SandboxMediaPaths,
) -> Result<(), RuntimeError> {
    let mut first_error = None;
    let (serve_front, serve_backend) = serve_socket_paths(paths);
    for path in [
        &paths.vhost_socket,
        &paths.nydusd_api_socket,
        &paths.firecracker_api_socket,
        &serve_front,
        &serve_backend,
    ] {
        if let Err(error) = remove_socket_file(path) {
            first_error.get_or_insert(error);
        }
    }
    if let Err(error) = remove_fifo_file(&media.fifo) {
        first_error.get_or_insert(error);
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

fn wait_writer_lock_free(store: &Path, timeout: Duration) -> Result<(), RuntimeError> {
    let deadline = Instant::now() + timeout;
    loop {
        match probe_store_writer_lock(store) {
            Ok(()) => return Ok(()),
            Err(RuntimeError::WriterLeaseHeld { detail }) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(RuntimeError::WriterLeaseHeld { detail });
                }
                std::thread::sleep((deadline - now).min(Duration::from_millis(20)));
            }
            Err(error) => return Err(error),
        }
    }
}

/// Kill a live-deferred runtime's processes WITHOUT nydusd's SIGTERM
/// checkpoint side effect: firecracker first, then nydusd, then memsnap
/// serve, discarding any retained capture child before buffers are cleaned.
fn remove_claimed_slot_dir(config: &RuntimeConfigV1, slot_dir: &Path) {
    let pool_root = config.socket_dir.join("pool");
    if slot_dir == pool_root || !slot_dir.starts_with(&pool_root) {
        return;
    }
    match fs::remove_dir_all(slot_dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => eprintln!(
            "agentvfs: failed to remove claimed warm pool slot dir {}: {error}",
            slot_dir.display()
        ),
    }
}

fn cleanup_runtime_effective_files(
    runtime: &SandboxRuntime,
    config: &RuntimeConfigV1,
    paths: &SandboxPaths,
    media: &SandboxMediaPaths,
) -> Result<(), RuntimeError> {
    let mut first_error = cleanup_sandbox_files(paths, media).err();
    if runtime.vhost_socket != paths.vhost_socket {
        if let Err(error) = remove_socket_file(&runtime.vhost_socket) {
            first_error.get_or_insert(error);
        }
    }
    if runtime.fc_api_socket != paths.firecracker_api_socket {
        if let Err(error) = remove_socket_file(&runtime.fc_api_socket) {
            first_error.get_or_insert(error);
        }
    }
    if runtime.fifo_path != media.fifo {
        if let Err(error) = remove_fifo_file(&runtime.fifo_path) {
            first_error.get_or_insert(error);
        }
    }
    if let Some(slot_dir) = &runtime.claimed_slot_dir {
        remove_claimed_slot_dir(config, slot_dir);
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

fn cleanup_persisted_runtime_files(
    persisted: &[ProcessRecord],
    config: &RuntimeConfigV1,
    paths: &SandboxPaths,
    media: &SandboxMediaPaths,
) -> Result<(), RuntimeError> {
    let mut first_error = cleanup_sandbox_files(paths, media).err();
    for record in persisted {
        let Some(extra) = &record.extra else {
            continue;
        };
        let path_field = |key: &str| -> Option<PathBuf> {
            extra.get(key).and_then(Value::as_str).map(PathBuf::from)
        };
        if let Some(slot_dir) = path_field("claimed_slot_dir") {
            remove_claimed_slot_dir(config, &slot_dir);
        }
        if let Some(fifo) = path_field("fifo") {
            if fifo != media.fifo {
                if let Err(error) = remove_fifo_file(&fifo) {
                    first_error.get_or_insert(error);
                }
            }
        }
        for key in ["vhost_socket", "fc_api_socket"] {
            if let Some(socket) = path_field(key) {
                if socket != paths.vhost_socket
                    && socket != paths.firecracker_api_socket
                    && socket.exists()
                {
                    if let Err(error) = remove_socket_file(&socket) {
                        first_error.get_or_insert(error);
                    }
                }
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Remove stale direct-name warm-pool sockets (`wf-<pool_id>-*.sock`) for a
/// per-sandbox pool whose slots have already been reaped and cleaned. A live
/// listener at one of those paths fails closed instead of unlinking it.
fn cleanup_stale_warm_sockets(socket_dir: &Path, pool_id: &str) -> Result<(), RuntimeError> {
    let prefix = format!("wf-{pool_id}-");
    let entries = match fs::read_dir(socket_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(state_io(socket_dir, "scan warm pool sockets", error)),
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with(&prefix) || !name.ends_with(".sock") {
            continue;
        }
        let path = entry.path();
        match probe_unix_socket(&path).map_err(RuntimeError::from)? {
            SocketProbe::Absent => {}
            SocketProbe::Stale => remove_socket_file(&path)?,
            SocketProbe::Live => {
                return Err(invalid(format!(
                    "warm pool socket {} is still live after pool close",
                    path.display()
                )))
            }
            SocketProbe::NotSocket { reason } => {
                return Err(invalid(format!(
                    "unexpected non-socket at warm pool socket path {}: {reason}",
                    path.display()
                )))
            }
        }
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static FORCE_LIVE_KILL_TIMEOUT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn kill_supervised_process(
    supervisor: &mut ProcessSupervisor,
    handle: ProcessHandle,
    kill_grace_ms: u64,
) -> Result<(), ProcessError> {
    #[cfg(test)]
    if FORCE_LIVE_KILL_TIMEOUT.with(|flag| flag.get()) {
        return Err(ProcessError::StopTimeout {
            child: handle.identity.pid,
            timeout_ms: kill_grace_ms,
        });
    }
    supervisor.kill(handle, kill_grace_ms).map(|_| ())
}

/// Kill FC, nydusd and per-sandbox serve without releasing lifetime target
/// pins. A failed kill restores the handle so a retry can confirm death
/// instead of forgetting the still-live owner; pins must only be released
/// by the caller after every direct process and shared family serve are
/// confirmed reaped.
fn kill_live_runtime_processes(
    runtime: &mut SandboxRuntime,
    config: &RuntimeConfigV1,
    kill_grace_ms: u64,
) -> Option<RuntimeError> {
    let mut cleanup_error: Option<RuntimeError> = None;
    runtime.vm_paused = false;
    runtime.parked_boundary = None;
    if let Some(mut capture) = runtime.retained_capture.take() {
        capture.discard_before_land(Some(config.timeouts.quiesce_ms.min(2_000)));
    }
    runtime.fifo.take();
    if let Some(handle) = runtime.firecracker.take() {
        if let Err(error) = kill_supervised_process(&mut runtime.supervisor, handle, kill_grace_ms)
        {
            runtime.firecracker = Some(handle);
            cleanup_error.get_or_insert(RuntimeError::from(error));
        }
    }
    if let Some(handle) = runtime.nydusd.take() {
        // SIGKILL avoids the daemon's SIGTERM agentvfs_checkpoint hook that
        // would otherwise mutate the branch ref during teardown.
        if let Err(error) = kill_supervised_process(&mut runtime.supervisor, handle, kill_grace_ms)
        {
            runtime.nydusd = Some(handle);
            cleanup_error.get_or_insert(RuntimeError::from(error));
        }
    }
    if let Some(handle) = runtime.serve.take() {
        if let Err(error) = kill_supervised_process(&mut runtime.supervisor, handle, kill_grace_ms)
        {
            runtime.serve = Some(handle);
            cleanup_error.get_or_insert(RuntimeError::from(error));
        }
    }
    if cleanup_error.is_none() {
        runtime.serve_sockets = None;
        runtime.started = false;
    }
    cleanup_error
}

/// Probe that the store's single-writer `writer.lock` is currently free.
/// Reads only: no store layout is created and no lock is retained.
fn probe_store_writer_lock(store: &Path) -> Result<(), RuntimeError> {
    let lock_path = store.join(WRITER_LOCK_FILE);
    if !lock_path.exists() {
        return Ok(());
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|error| state_io(&lock_path, "open writer.lock", error))?;
    for attempt in 0..8u32 {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) => {
                if attempt == 7 {
                    return Err(RuntimeError::WriterLeaseHeld {
                        detail: format!(
                            "store {} writer.lock is held by another live writer",
                            store.display()
                        ),
                    });
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(state_io(&lock_path, "lock writer.lock", error))
            }
        }
    }
    Ok(())
}

fn signal_process_identity(identity: &ProcessIdentity, signal: i32) -> Result<(), RuntimeError> {
    // SAFETY: pidfd_open is a plain syscall returning a new fd or -1.
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, identity.pid as libc::pid_t, 0u32) };
    if raw < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        return Err(RuntimeError::from(ProcessError::SignalFailed {
            child: identity.pid,
            signal,
            reason: format!("pidfd_open: {error}"),
        }));
    }
    let pidfd = raw as i32;
    // Re-verify the recorded start time AFTER opening the pidfd; a reused
    // PID must never be signalled.
    let verified = match process_identity(identity.pid) {
        Ok(observed) => observed == *identity,
        Err(_) => false,
    };
    let result = if verified {
        // SAFETY: pidfd is a valid fd and the siginfo pointer is null.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                pidfd,
                signal as libc::c_int,
                std::ptr::null::<libc::siginfo_t>(),
                0u32,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                Ok(())
            } else {
                Err(RuntimeError::from(ProcessError::SignalFailed {
                    child: identity.pid,
                    signal,
                    reason: format!("pidfd_send_signal: {error}"),
                }))
            }
        }
    } else {
        Ok(())
    };
    // SAFETY: pidfd was returned by pidfd_open above and is owned here.
    unsafe {
        libc::close(pidfd);
    }
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IdentityLife {
    Gone,
    Running,
    Zombie,
    PidReused { observed_start_time_ticks: u64 },
}

fn observed_life(identity: &ProcessIdentity) -> Result<IdentityLife, RuntimeError> {
    match observe_process(identity).map_err(RuntimeError::from)? {
        ProcessObservation::Gone => Ok(IdentityLife::Gone),
        ProcessObservation::Running { .. } => Ok(IdentityLife::Running),
        ProcessObservation::Zombie { .. } => Ok(IdentityLife::Zombie),
        ProcessObservation::PidReused {
            observed_start_time_ticks,
            ..
        } => Ok(IdentityLife::PidReused {
            observed_start_time_ticks,
        }),
    }
}

fn pid_reused_error(identity: &ProcessIdentity, observed_start_time_ticks: u64) -> RuntimeError {
    RuntimeError::from(ProcessError::PidReused {
        recorded: *identity,
        observed_start_time_ticks,
    })
}

fn proc_pgrp_and_state(pid: u32) -> Option<(char, u32)> {
    let bytes = fs::read(format!("/proc/{pid}/stat")).ok()?;
    let close = bytes.iter().rposition(|&byte| byte == b')')?;
    let rest = std::str::from_utf8(&bytes[close + 1..]).ok()?;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let _ppid = fields.next()?;
    let pgrp = fields.next()?.parse::<u32>().ok()?;
    Some((state, pgrp))
}

/// Count live or zombie members of `pgid` other than `exclude_pid`. Used
/// while the verified zombie/leader still pins the pid and process group.
fn group_other_members(pgid: u32, exclude_pid: u32) -> Result<usize, RuntimeError> {
    let entries = fs::read_dir("/proc")
        .map_err(|error| invalid(format!("read /proc for process group {pgid}: {error}")))?;
    let mut count = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        if pid == exclude_pid {
            continue;
        }
        if let Some((state, pgrp)) = proc_pgrp_and_state(pid) {
            if pgrp == pgid && state != 'X' && state != 'x' {
                count += 1;
            }
        }
    }
    Ok(count)
}

fn signal_process_group(pgid: u32, signal: i32) -> Result<(), RuntimeError> {
    loop {
        // SAFETY: plain kill(2) on a negative pid targets the process group.
        let rc = unsafe { libc::kill(-(pgid as libc::pid_t), signal) };
        if rc == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        return Err(RuntimeError::from(ProcessError::SignalFailed {
            child: pgid,
            signal,
            reason: format!("kill(-{pgid}): {error}"),
        }));
    }
}

/// Signal the leader's process group only while the recorded leader identity
/// is observed as Running or Zombie (its recorded start time still matches).
/// A PID-reused identity is never allowed into any group signal or scan path.
fn signal_group_for_live_identity(
    identity: &ProcessIdentity,
    signal: i32,
) -> Result<(), RuntimeError> {
    match observed_life(identity)? {
        IdentityLife::Running | IdentityLife::Zombie => {
            if group_other_members(identity.pid, identity.pid)? > 0 {
                signal_process_group(identity.pid, signal)?;
            }
            Ok(())
        }
        IdentityLife::PidReused {
            observed_start_time_ticks,
        } => Err(pid_reused_error(identity, observed_start_time_ticks)),
        IdentityLife::Gone => Ok(()),
    }
}

fn wait_group_empty(pgid: u32, exclude_pid: u32, timeout: Duration) -> Result<bool, RuntimeError> {
    let deadline = Instant::now() + timeout;
    loop {
        if group_other_members(pgid, exclude_pid)? == 0 {
            return Ok(true);
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(false);
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(10)));
    }
}

/// Remaining process-group members are always cleaned up before an identity
/// is considered stopped. `term_grace_ms` covers the TERM window (skipping
/// the TERM signal itself when `send_term` is false because the caller
/// already signalled the group), then escalation uses SIGKILL for all
/// remaining members. A non-empty group at the deadline is a StopTimeout so
/// the service retains Failed + the recorded identity instead of committing
/// Stopped with live descendants.
fn cleanup_group_members(
    identity: &ProcessIdentity,
    term_grace_ms: Option<u64>,
    kill_grace_ms: u64,
    send_term: bool,
) -> Result<(), RuntimeError> {
    let pgid = identity.pid;
    if group_other_members(pgid, identity.pid)? == 0 {
        return Ok(());
    }
    if let Some(term_ms) = term_grace_ms {
        if send_term {
            signal_process_group(pgid, libc::SIGTERM)?;
        }
        if wait_group_empty(pgid, identity.pid, Duration::from_millis(term_ms.max(1)))? {
            return Ok(());
        }
    }
    if group_other_members(pgid, identity.pid)? > 0 {
        signal_process_group(pgid, libc::SIGKILL)?;
        if !wait_group_empty(
            pgid,
            identity.pid,
            Duration::from_millis(kill_grace_ms.max(1)),
        )? {
            return Err(RuntimeError::from(ProcessError::StopTimeout {
                child: identity.pid,
                timeout_ms: kill_grace_ms,
            }));
        }
    }
    Ok(())
}

fn remaining_ms(deadline: Instant) -> u64 {
    let remaining = deadline.saturating_duration_since(Instant::now());
    u64::try_from(remaining.as_millis())
        .unwrap_or(u64::MAX)
        .max(1)
}

fn terminate_running_identity(
    identity: &ProcessIdentity,
    term_grace_ms: Option<u64>,
    kill_grace_ms: u64,
) -> Result<(), RuntimeError> {
    if let Some(term_ms) = term_grace_ms {
        signal_process_identity(identity, libc::SIGTERM)?;
        signal_group_for_live_identity(identity, libc::SIGTERM)?;
        let deadline = Instant::now() + Duration::from_millis(term_ms.max(1));
        loop {
            match observed_life(identity)? {
                IdentityLife::Gone | IdentityLife::Zombie => {
                    // The leader stopped, but group descendants may still be
                    // alive (for example a fast-reaped leader with a
                    // TERM-ignoring descendant). Keep checking the group and
                    // finish the remaining grace/escalation window.
                    return cleanup_group_members(
                        identity,
                        Some(remaining_ms(deadline)),
                        kill_grace_ms,
                        false,
                    );
                }
                IdentityLife::PidReused {
                    observed_start_time_ticks,
                } => {
                    return Err(pid_reused_error(identity, observed_start_time_ticks));
                }
                IdentityLife::Running => {}
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            std::thread::sleep((deadline - now).min(Duration::from_millis(10)));
        }
    }
    match observed_life(identity)? {
        IdentityLife::Running => {
            signal_process_identity(identity, libc::SIGKILL)?;
            signal_group_for_live_identity(identity, libc::SIGKILL)?;
        }
        IdentityLife::Gone | IdentityLife::Zombie => {
            return cleanup_group_members(identity, None, kill_grace_ms, false);
        }
        IdentityLife::PidReused {
            observed_start_time_ticks,
        } => {
            return Err(pid_reused_error(identity, observed_start_time_ticks));
        }
    }
    let deadline = Instant::now() + Duration::from_millis(kill_grace_ms.max(1));
    loop {
        match observed_life(identity)? {
            IdentityLife::Gone | IdentityLife::Zombie => {
                return cleanup_group_members(identity, None, remaining_ms(deadline), false);
            }
            IdentityLife::PidReused {
                observed_start_time_ticks,
            } => {
                return Err(pid_reused_error(identity, observed_start_time_ticks));
            }
            IdentityLife::Running => {}
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(RuntimeError::from(ProcessError::StopTimeout {
                child: identity.pid,
                timeout_ms: kill_grace_ms,
            }));
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(10)));
    }
}

fn terminate_identity(
    identity: &ProcessIdentity,
    term_grace_ms: Option<u64>,
    kill_grace_ms: u64,
) -> Result<(), RuntimeError> {
    match observed_life(identity)? {
        IdentityLife::PidReused {
            observed_start_time_ticks,
        } => Err(pid_reused_error(identity, observed_start_time_ticks)),
        IdentityLife::Gone | IdentityLife::Zombie => {
            cleanup_group_members(identity, term_grace_ms, kill_grace_ms, true)
        }
        IdentityLife::Running => terminate_running_identity(identity, term_grace_ms, kill_grace_ms),
    }
}

fn cleanup_orphan_records(
    processes: &[ProcessRecord],
    term_grace_ms: Option<u64>,
    kill_grace_ms: u64,
) -> Result<(), RuntimeError> {
    // Firecracker first, then nydusd, then any other recorded role.
    let mut ordered: Vec<&ProcessRecord> = processes.iter().collect();
    ordered.sort_by_key(|record| match record.role.as_str() {
        "firecracker" => 0,
        "nydusd" => 1,
        _ => 2,
    });
    for record in ordered {
        let Some(identity) = record.identity else {
            continue;
        };
        terminate_identity(&identity, term_grace_ms, kill_grace_ms)?;
    }
    Ok(())
}

fn stopped_from_record(record: &ProcessRecord) -> ProcessRecord {
    ProcessRecord {
        key: record.key.clone(),
        role: record.role.clone(),
        status: ProcessStateStatus::Stopped,
        identity: record.identity,
        socket: record.socket.clone(),
        extra: record.extra.clone(),
    }
}

fn read_persisted_processes(paths: &SandboxPaths) -> Vec<ProcessRecord> {
    let store = ProcessStateStore::in_dir(&paths.state_dir);
    match store.read() {
        Ok(Some(record)) => record.processes,
        Ok(None) | Err(_) => Vec::new(),
    }
}

/// Atomically upsert one spawned process identity into the rebuildable
/// process-state cache, preserving the service's persisted cache/config and
/// sibling process records. Called immediately after spawn and before any
/// readiness/HTTP work so a crash leaves a recoverable identity on disk.
fn merge_spawned_process(
    handle: &crate::sandbox_runtime::SandboxHandle,
    paths: &SandboxPaths,
    role: &str,
    process: ProcessHandle,
    socket: PathBuf,
) -> Result<(), RuntimeError> {
    merge_spawned_process_extra(handle, paths, role, process, socket, None)
}

fn merge_spawned_process_extra(
    handle: &crate::sandbox_runtime::SandboxHandle,
    paths: &SandboxPaths,
    role: &str,
    process: ProcessHandle,
    socket: PathBuf,
    extra: Option<Value>,
) -> Result<(), RuntimeError> {
    merge_spawned_process_record(
        handle,
        paths,
        role,
        role,
        ProcessStateStatus::Starting,
        process,
        socket,
        extra,
    )
}

#[allow(clippy::too_many_arguments)]
fn merge_spawned_process_record(
    handle: &crate::sandbox_runtime::SandboxHandle,
    paths: &SandboxPaths,
    key: &str,
    role: &str,
    status: ProcessStateStatus,
    process: ProcessHandle,
    socket: PathBuf,
    extra: Option<Value>,
) -> Result<(), RuntimeError> {
    merge_spawned_process_record_in_dir(
        handle,
        &paths.state_dir,
        key,
        role,
        status,
        process,
        socket,
        extra,
    )
}

#[allow(clippy::too_many_arguments)]
fn merge_spawned_process_record_in_dir(
    handle: &crate::sandbox_runtime::SandboxHandle,
    state_dir: &Path,
    key: &str,
    role: &str,
    status: ProcessStateStatus,
    process: ProcessHandle,
    socket: PathBuf,
    extra: Option<Value>,
) -> Result<(), RuntimeError> {
    let store = ProcessStateStore::in_dir(state_dir);
    let _guard = store.lock().map_err(RuntimeError::from)?;
    let mut record = match store.read() {
        Ok(Some(record)) => record,
        Ok(None) => {
            ProcessStateRecord::new(handle.sandbox_id.as_str()).with_generation(handle.generation)
        }
        Err(error) => return Err(RuntimeError::from(error)),
    };
    let mut process_record = ProcessRecord::new(key, role, status)
        .with_identity(process.identity)
        .with_socket(socket);
    if let Some(extra) = extra {
        process_record = process_record.with_extra(extra);
    }
    process_record.validate().map_err(RuntimeError::from)?;
    if let Some(existing) = record
        .processes
        .iter_mut()
        .find(|existing| existing.key == process_record.key)
    {
        *existing = process_record;
    } else {
        record.push_process(process_record);
    }
    record.touch();
    store.write_locked(&record).map_err(RuntimeError::from)
}

fn remove_process_record(
    state_dir: &Path,
    key: &str,
    identity: ProcessIdentity,
) -> Result<(), RuntimeError> {
    let store = ProcessStateStore::in_dir(state_dir);
    let _guard = store.lock().map_err(RuntimeError::from)?;
    let Some(mut record) = store.read().map_err(RuntimeError::from)? else {
        return Ok(());
    };
    let previous = record.processes.len();
    record
        .processes
        .retain(|process| process.key != key || process.identity != Some(identity));
    if record.processes.len() == previous {
        return Ok(());
    }
    record.touch();
    store.write_locked(&record).map_err(RuntimeError::from)
}

#[allow(clippy::too_many_arguments)]
fn persist_seed_serve(
    parent: &crate::sandbox_runtime::SandboxHandle,
    state_dir: &Path,
    serve_handle: ProcessHandle,
    socket: PathBuf,
    serve_id: &str,
    serve_log: &Path,
    status: ProcessStateStatus,
    checkpoint: &CheckpointRef,
    pair_count: usize,
    execution_seed: bool,
) -> Result<(), RuntimeError> {
    merge_spawned_process_record_in_dir(
        parent,
        state_dir,
        SEED_SERVE_PROCESS_KEY,
        "serve",
        status,
        serve_handle,
        socket,
        Some(json!({
            "family_serve_id": serve_id,
            "family_manifest": checkpoint.manifest.map(|manifest| hash_to_hex(&manifest)),
            "checkpoint_commit": hash_to_hex(&checkpoint.commit),
            "checkpoint_generation": checkpoint.generation,
            "pair_count": pair_count,
            "execution_seed": execution_seed,
            "log": path_string(serve_log),
        })),
    )
}

#[cfg(test)]
thread_local! {
    static FORCE_POST_SPAWN_PERSIST_ERROR: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

fn persist_family_serve_for_children(
    children: &[ForkChildCall],
    child_pairs: &[ChildSocketPair],
    family_manifest: Hash,
    serve_handle: ProcessHandle,
    serve_id: &str,
    serve_log: &Path,
) -> Result<(), RuntimeError> {
    let pair_indices: Vec<usize> = (0..children.len()).collect();
    persist_family_serve_for_children_at(
        children,
        child_pairs,
        &pair_indices,
        child_pairs.len(),
        family_manifest,
        serve_handle,
        serve_id,
        serve_log,
    )
}

#[allow(clippy::too_many_arguments)]
fn persist_family_serve_for_children_at(
    children: &[ForkChildCall],
    child_pairs: &[ChildSocketPair],
    pair_indices: &[usize],
    pair_count: usize,
    family_manifest: Hash,
    serve_handle: ProcessHandle,
    serve_id: &str,
    serve_log: &Path,
) -> Result<(), RuntimeError> {
    if children.len() != child_pairs.len() || children.len() != pair_indices.len() {
        return Err(invalid("family persistence topology length mismatch"));
    }
    let mut first_error: Option<RuntimeError> = None;
    for ((child, pair), pair_index) in children
        .iter()
        .zip(child_pairs.iter())
        .zip(pair_indices.iter())
    {
        if *pair_index >= pair_count {
            return Err(invalid("family persistence pair index is out of bounds"));
        }
        let extra = json!({
            "family_serve_id": serve_id,
            "family_manifest": hash_to_hex(&family_manifest),
            "log": path_string(serve_log),
            "pair_index": *pair_index,
            "pair_count": pair_count,
        });
        if let Err(error) = merge_spawned_process_extra(
            &child.handle,
            &child.paths,
            "serve",
            serve_handle,
            pair.front.clone(),
            Some(extra),
        ) {
            first_error.get_or_insert(error);
        }
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    #[cfg(test)]
    if FORCE_POST_SPAWN_PERSIST_ERROR.with(|flag| flag.replace(false)) {
        return Err(invalid("injected post-spawn persistence failure"));
    }
    Ok(())
}

fn cas_contains_pending(cas: &CasTruth, record: &PendingCheckpointRecord) -> bool {
    cas.head.is_some_and(|head| {
        cas.published.iter().any(|checkpoint| {
            checkpoint.commit == head && checkpoint.manifest == Some(record.manifest)
        })
    })
}

fn read_cas_truth(
    store_root: &Path,
    parent_layers: &[PathBuf],
    branch: &str,
) -> Result<CasTruth, RuntimeError> {
    let empty = || CasTruth {
        branch: branch.to_string(),
        head: None,
        published: Vec::new(),
        durable_manifests: Vec::new(),
    };
    let version = store_root.join("version");
    if !version.exists()
        || !store_root.join("data.pack").exists()
        || !store_root.join("meta.log").exists()
    {
        return Ok(empty());
    }
    let store = open_object_store_read_only_layered(store_root, parent_layers)?;
    let Some(target) = store
        .read_ref(branch)
        .map_err(|error| invalid(format!("read branch ref {branch}: {error}")))?
    else {
        return Ok(empty());
    };
    let tag = store.object_tag(&target).map_err(|error| {
        invalid(format!(
            "read branch target {}: {error}",
            hash_to_hex(&target)
        ))
    })?;
    let mut published = Vec::new();
    let mut durable_manifests = Vec::new();
    let mut mem_layers: Option<Vec<MemStore>> = None;
    if tag.as_slice() == COMMIT_TAG {
        let mut stack = vec![target];
        let mut seen: BTreeSet<Hash> = BTreeSet::new();
        while let Some(commit_hash) = stack.pop() {
            if !seen.insert(commit_hash) {
                continue;
            }
            if seen.len() > 4096 {
                return Err(invalid("commit ancestry exceeds 4096 commits"));
            }
            let commit = store.read_commit(&commit_hash).map_err(|error| {
                invalid(format!(
                    "read commit {}: {error}",
                    hash_to_hex(&commit_hash)
                ))
            })?;
            let manifest = commit.runtime_snapshot_ref;
            let manifest_depth = if let Some(manifest) = manifest {
                let layers = match mem_layers.as_ref() {
                    Some(layers) => layers,
                    None => {
                        let opened = open_memory_layers_read_only_cfg(store_root, parent_layers)
                                .map_err(|error| {
                                    invalid(format!(
                                        "open memory store {} during recovery: {error}",
                                        store_root.display()
                                    ))
                                })?;
                        mem_layers = Some(opened);
                        mem_layers.as_ref().expect("just inserted")
                    }
                };
                let head = layered_manifest_head(layers, &manifest).map_err(|error| {
                    invalid(format!(
                        "recovery manifest head {}: {error}",
                        hash_to_hex(&manifest)
                    ))
                })?;
                if !head.is_fc() || head.block_count != 1 {
                    return Err(invalid(format!(
                        "recovery manifest {} is not the single-block FC shape",
                        hash_to_hex(&manifest)
                    )));
                }
                layered_verify_closure(layers, &[manifest]).map_err(|error| {
                    invalid(format!(
                        "recovery manifest closure {}: {error}",
                        hash_to_hex(&manifest)
                    ))
                })?;
                if !durable_manifests.contains(&manifest) {
                    durable_manifests.push(manifest);
                }
                Some(head.depth)
            } else {
                None
            };
            published.push(PublishedCheckpoint {
                commit: commit_hash,
                tree: commit.tree,
                manifest,
                manifest_depth,
                runtime_snapshot_ref: manifest,
                runtime_compat: commit.runtime_compat,
            });
            for parent in commit.parents.iter().rev() {
                stack.push(*parent);
            }
        }
    } else if tag.as_slice() == b"tree" {
        published.push(PublishedCheckpoint {
            commit: target,
            tree: target,
            manifest: None,
            manifest_depth: None,
            runtime_snapshot_ref: None,
            runtime_compat: None,
        });
    } else {
        return Err(invalid(format!(
            "branch {branch} names unsupported object tag {:?}",
            String::from_utf8_lossy(&tag)
        )));
    }
    Ok(CasTruth {
        branch: branch.to_string(),
        head: Some(target),
        published,
        durable_manifests,
    })
}

fn read_log_tail(path: &Path, max_bytes: usize) -> String {
    let Ok(bytes) = fs::read(path) else {
        return String::new();
    };
    let start = bytes.len().saturating_sub(max_bytes);
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

// ---------------------------------------------------------------------------
// Live-deferred transactions (Phase 2/3)
// ---------------------------------------------------------------------------

struct LiveTxProgress {
    dirty_fetch: FetchState,
    pending: Option<PendingCheckpointRecord>,
    capture: Option<RetainedLiveCapture>,
    vm_resumed: bool,
    temp_vmstate: Option<PathBuf>,
    canonical: Option<(PathBuf, PathBuf)>,
    quiesce: Option<GuestQuiesce>,
    pause_attempted: bool,
    paused: bool,
}

impl LiveTxProgress {
    fn new() -> Self {
        Self {
            dirty_fetch: FetchState::NotIssued,
            pending: None,
            capture: None,
            vm_resumed: false,
            temp_vmstate: None,
            canonical: None,
            quiesce: None,
            pause_attempted: false,
            paused: false,
        }
    }
}

fn persist_pending_record(
    observer: &mut dyn LiveTransactionObserver,
    progress: &mut LiveTxProgress,
    record: &PendingCheckpointRecord,
) -> Result<(), RuntimeError> {
    record.validate()?;
    observer.pending_updated(record)?;
    progress.dirty_fetch = record.dirty_fetch;
    progress.pending = Some(record.clone());
    Ok(())
}

fn fc_identity_of(handle: &ProcessHandle) -> FcProcessIdentity {
    FcProcessIdentity {
        pid: handle.identity.pid,
        start_time_ticks: handle.identity.start_time_ticks,
    }
}

fn quiesce_guest_before_checkpoint(
    runtime: &mut SandboxRuntime,
    config: &RuntimeConfigV1,
    op_id: &crate::sandbox_runtime::OperationId,
) -> Result<GuestQuiesce, RuntimeError> {
    runtime.ensure_firecracker_alive()?;
    if let Some(quiesce) = detect_fresh_parked_boundary(runtime, op_id)? {
        return Ok(quiesce);
    }
    let timeout_ms = config.timeouts.quiesce_ms;
    let seq = CHECKPOINT_QUIESCE_SEQ;
    runtime.write_guest_line(&format!("DRAIN {seq}"), timeout_ms.min(5_000))?;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
    loop {
        runtime.ensure_firecracker_alive()?;
        let lines = runtime.guest_reader.poll_lines()?;
        for line in lines {
            if line_matches_watchdog_seq(&line, seq) {
                return Err(RuntimeError::GuestQuiesceFailed {
                    detail: format!(
                        "guest drain watchdog fired before checkpoint quiesce ack: {line}"
                    ),
                });
            }
            if line_matches_marker_seq(&line, GUEST_GO_BAD_MARKER, seq) {
                return Err(RuntimeError::GuestQuiesceFailed {
                    detail: format!("guest rejected GO before checkpoint quiesce ack: {line}"),
                });
            }
            if line_matches_marker_seq(&line, RBDRAIN_SYNCED_MARKER, seq) {
                return Ok(GuestQuiesce::Drain { seq });
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(RuntimeError::GuestQuiesceFailed {
                detail: format!(
                    "guest did not acknowledge RBDRAIN_SYNCED seq={seq} before checkpoint within {timeout_ms}ms"
                ),
            });
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(20)));
    }
}

fn guest_quiesce_to_pending(quiesce: GuestQuiesce) -> PendingQuiesce {
    let (kind, seq) = match quiesce {
        GuestQuiesce::Drain { seq } => (PendingQuiesceKind::Drain, seq),
        GuestQuiesce::ParkedGo { seq } => (PendingQuiesceKind::ParkedGo, seq),
    };
    PendingQuiesce { kind, seq }
}

fn pending_quiesce_to_guest(quiesce: PendingQuiesce) -> GuestQuiesce {
    match quiesce.kind {
        PendingQuiesceKind::Drain => GuestQuiesce::Drain { seq: quiesce.seq },
        PendingQuiesceKind::ParkedGo => GuestQuiesce::ParkedGo { seq: quiesce.seq },
    }
}

fn resolve_record_quiesce(
    record: &PendingCheckpointRecord,
    config: &RuntimeConfigV1,
) -> Result<Option<GuestQuiesce>, RuntimeError> {
    if let Some(quiesce) = record.quiesce {
        return Ok(Some(pending_quiesce_to_guest(quiesce)));
    }
    read_quiesce_sidecar(config, &record.manifest)
}

fn release_guest_after_resume(
    runtime: &mut SandboxRuntime,
    config: &RuntimeConfigV1,
    quiesce: Option<GuestQuiesce>,
    lineage: &str,
) -> Result<(), RuntimeError> {
    if let Some(GuestQuiesce::Drain { seq }) = quiesce {
        let token = format!("GO {seq} - lin:{lineage}");
        runtime.release_guest_go(seq, &token, config.timeouts.quiesce_ms)?;
    }
    Ok(())
}

fn checked_resume_with_record(
    runtime: &mut SandboxRuntime,
    config: &RuntimeConfigV1,
    record: &mut PendingCheckpointRecord,
    observer: &mut dyn LiveTransactionObserver,
    progress: &mut LiveTxProgress,
    phase: &str,
) -> Result<(), RuntimeError> {
    let resume_timeout = config.timeouts.quiesce_ms.clamp(100, 5_000);
    fc_call_empty(
        &runtime.fc_api_socket,
        "PATCH",
        "/vm",
        Some(&json!({"state": "Resumed"})),
        resume_timeout,
        phase,
    )?;
    runtime.vm_paused = false;
    if let Some(cow) = &runtime.cow {
        cow.mark_resumed()
            .map_err(|error| invalid(format!("mark COW resume fence: {error}")))?;
        cow.unfreeze(Duration::from_millis(resume_timeout))
            .map_err(|error| invalid(format!("unfreeze COW resume fence: {error}")))?;
    }
    record.vm_resumed = true;
    record.vm_paused = true;
    record.guest_released = false;
    let mut capture_marked = false;
    if let Some(capture) = progress.capture.as_mut() {
        if !capture.is_resumed() {
            let resumed_at = monotonic_now_ns();
            capture
                .mark_resumed(resumed_at)
                .map_err(|error| error.to_runtime_error())?;
            record.resumed_at_ns = Some(resumed_at);
            capture_marked = true;
        }
    }
    if !capture_marked {
        if let Some(capture) = runtime.retained_capture.as_mut() {
            if !capture.is_resumed() {
                let resumed_at = monotonic_now_ns();
                capture
                    .mark_resumed(resumed_at)
                    .map_err(|error| error.to_runtime_error())?;
                record.resumed_at_ns = Some(resumed_at);
            }
        }
    }
    persist_pending_record(observer, progress, record)?;
    Ok(())
}

fn complete_guest_release(
    runtime: &mut SandboxRuntime,
    config: &RuntimeConfigV1,
    quiesce: Option<GuestQuiesce>,
    record: &mut PendingCheckpointRecord,
    observer: &mut dyn LiveTransactionObserver,
    progress: &mut LiveTxProgress,
) -> Result<(), RuntimeError> {
    let lineage = format!(
        "inplace{}",
        quiesce
            .map(GuestQuiesce::seq)
            .or(record.quiesce.map(|quiesce| quiesce.seq))
            .unwrap_or(0)
    );
    release_guest_after_resume(runtime, config, quiesce, &lineage)?;
    record.vm_resumed = true;
    record.guest_released = true;
    record.vm_paused = false;
    persist_pending_record(observer, progress, record)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn fail_land_release_fence(
    runtime: &mut SandboxRuntime,
    config: &RuntimeConfigV1,
    paths: &SandboxPaths,
    media: &SandboxMediaPaths,
    record: &mut PendingCheckpointRecord,
    observer: &mut dyn LiveTransactionObserver,
    progress: &mut LiveTxProgress,
    error: RuntimeError,
) -> Result<(), RuntimeError> {
    record.vm_paused = true;
    record.vm_resumed = !runtime.vm_paused;
    record.guest_released = false;
    record.detail = Some(format!("land release fence failed: {error}"));
    let _ = persist_pending_record(observer, progress, record);
    observer.resume_fence(false);
    abort_live_generation(runtime, config, paths, media);
    Err(error)
}

fn fence_land_release(
    runtime: &mut SandboxRuntime,
    config: &RuntimeConfigV1,
    paths: &SandboxPaths,
    media: &SandboxMediaPaths,
    record: &mut PendingCheckpointRecord,
    observer: &mut dyn LiveTransactionObserver,
    progress: &mut LiveTxProgress,
) -> Result<(), RuntimeError> {
    let quiesce = resolve_record_quiesce(record, config)?;
    let capture_unresumed = runtime
        .retained_capture
        .as_ref()
        .is_some_and(|capture| !capture.is_resumed());
    let needs_release = record.vm_paused
        || runtime.vm_paused
        || !record.vm_resumed
        || !record.guest_released
        || capture_unresumed;
    if !needs_release {
        return Ok(());
    }
    if quiesce.is_none() && (record.vm_paused || !record.guest_released) {
        return fail_land_release_fence(
            runtime,
            config,
            paths,
            media,
            record,
            observer,
            progress,
            RuntimeError::GuestQuiesceFailed {
                detail: "pending record lacks quiesce kind/seq for the land release fence".into(),
            },
        );
    }
    if let Err(error) = checked_resume_with_record(
        runtime,
        config,
        record,
        observer,
        progress,
        "firecracker-resume-fence",
    ) {
        return fail_land_release_fence(
            runtime, config, paths, media, record, observer, progress, error,
        );
    }
    if let Err(error) = complete_guest_release(runtime, config, quiesce, record, observer, progress)
    {
        return fail_land_release_fence(
            runtime, config, paths, media, record, observer, progress, error,
        );
    }
    Ok(())
}

fn apply_resume_fence(
    runtime: &mut SandboxRuntime,
    config: &RuntimeConfigV1,
    paths: &SandboxPaths,
    media: &SandboxMediaPaths,
    observer: &mut dyn LiveTransactionObserver,
    quiesce: Option<GuestQuiesce>,
) -> bool {
    let resume_timeout = config.timeouts.quiesce_ms.clamp(100, 5_000);
    let resumed = fc_call_empty(
        &runtime.fc_api_socket,
        "PATCH",
        "/vm",
        Some(&json!({"state": "Resumed"})),
        resume_timeout,
        "firecracker-resume-fence",
    );
    match resumed {
        Ok(()) => {
            runtime.vm_paused = false;
            if let Some(cow) = &runtime.cow {
                let _ = cow.mark_resumed();
            }
            let lineage = format!("inplace{}", quiesce.map(GuestQuiesce::seq).unwrap_or(0));
            if release_guest_after_resume(runtime, config, quiesce, &lineage).is_err() {
                observer.resume_fence(false);
                abort_live_generation(runtime, config, paths, media);
                return false;
            }
            observer.resume_fence(true);
            true
        }
        Err(_) => {
            observer.resume_fence(false);
            abort_live_generation(runtime, config, paths, media);
            false
        }
    }
}

fn abort_live_generation(
    runtime: &mut SandboxRuntime,
    config: &RuntimeConfigV1,
    paths: &SandboxPaths,
    media: &SandboxMediaPaths,
) {
    runtime.join_seed_build();
    let kill_error =
        kill_live_runtime_processes(runtime, config, config.kill_escalation.kill_grace_ms);
    let _ = cleanup_runtime_effective_files(runtime, config, paths, media);
    if kill_error.is_none() && runtime.family.is_none() {
        drop(runtime.target_pins.take());
        drop(runtime.storage_seed.take());
    }
    let _ = wait_writer_lock_free(
        &config.store,
        Duration::from_millis(config.kill_escalation.kill_grace_ms.max(100)),
    );
}

#[allow(clippy::too_many_arguments)]
fn pending_record_from_meta(
    operation_id: &crate::sandbox_runtime::OperationId,
    is_root: bool,
    prepared: &PreparedRuntimeFs,
    meta: &CapturedArtifactMeta,
    vmstate: PathBuf,
    config: &RuntimeConfigV1,
    dirty_fetch: FetchState,
    dirty_parent: Option<Hash>,
    quiesce: GuestQuiesce,
) -> PendingCheckpointRecord {
    PendingCheckpointRecord {
        operation_id: operation_id.clone(),
        is_root,
        tree: prepared.tree,
        expected_old: prepared.expected_old,
        manifest: meta.manifest,
        manifest_depth: meta.manifest_depth,
        shape: capture_shape_to_pending(&meta.shape),
        mem_size: meta.mem_size,
        tail_hash: meta.tail_hash,
        vmstate,
        store: config.store.clone(),
        dirty_parent,
        dirty_fetch,
        state: PendingState::Captured,
        vm_paused: true,
        resumed_at_ns: None,
        blocked_subsequent_boundaries: false,
        capture_retained: true,
        quiesce: Some(guest_quiesce_to_pending(quiesce)),
        vm_resumed: false,
        guest_released: false,
        detail: None,
    }
}

fn handle_live_checkpoint_error(
    runtime: &mut SandboxRuntime,
    config: &RuntimeConfigV1,
    paths: &SandboxPaths,
    media: &SandboxMediaPaths,
    progress: &mut LiveTxProgress,
    observer: &mut dyn LiveTransactionObserver,
    error: RuntimeError,
) -> Result<BackendLiveCheckpointOutcome, RuntimeError> {
    if let Some(cow) = &runtime.cow {
        if let Err(unfreeze_error) = cow.unfreeze(Duration::from_millis(config.timeouts.quiesce_ms))
        {
            eprintln!(
                "agentvfs: COW unfreeze during checkpoint error handling failed: {unfreeze_error}"
            );
        }
    }
    if let Some(mut capture) = progress.capture.take() {
        let retain = progress.pending.as_ref().is_some_and(|pending| {
            matches!(
                pending.state,
                PendingState::Captured | PendingState::Uncertain
            )
        });
        if retain {
            runtime.retained_capture = Some(capture);
        } else {
            capture.discard_before_land(Some(config.timeouts.quiesce_ms.min(2_000)));
        }
    }
    if progress.pending.is_some() {
        return Err(error);
    }
    if let Some(temp) = progress.temp_vmstate.take() {
        let _ = fs::remove_file(temp);
    }
    if let Some((vmstate, sidecar)) = progress.canonical.take() {
        let _ = fs::remove_file(vmstate);
        let _ = fs::remove_file(sidecar);
    }
    let quiesce = progress.quiesce;
    if progress.pause_attempted && !progress.paused {
        // The pause request itself failed (including an accepted Pause whose
        // response was lost). The VM may be paused: attempt a bounded resume
        // and, for a drained guest, require the GO ack before reporting the
        // original error; otherwise tear the generation down.
        let _ = apply_resume_fence(runtime, config, paths, media, observer, quiesce);
        return Err(error);
    }
    // No pending artifact survived. A pre-fetch failure after a successful
    // pause gets a best-effort resume fence (including the guest GO release
    // for drained guests); once the dirty fetch-and-clear was issued,
    // resuming for continuation is forbidden, so the paused generation is
    // stopped cleanly (stop/restore or new swap-safe root required).
    if progress.dirty_fetch == FetchState::NotIssued {
        let context = CleanupContext {
            dirty_fetch: progress.dirty_fetch,
            capture_retained: false,
        };
        let policy = error.cleanup(&context);
        if matches!(
            policy,
            CleanupPolicy::NoStateChange
                | CleanupPolicy::ConfirmLeaseRelease
                | CleanupPolicy::BestEffortResumeFence
                | CleanupPolicy::DiscardRootCaptureResumeFence
        ) {
            if progress.pause_attempted {
                let _ = apply_resume_fence(runtime, config, paths, media, observer, quiesce);
            } else {
                let _ = release_guest_after_resume(
                    runtime,
                    config,
                    quiesce,
                    &format!("inplace{}", quiesce.map(GuestQuiesce::seq).unwrap_or(0)),
                );
                observer.resume_fence(true);
            }
            return Err(error);
        }
    }
    observer.resume_fence(false);
    abort_live_generation(runtime, config, paths, media);
    Err(error)
}

#[allow(clippy::too_many_arguments)]
fn refresh_storage_seed(
    backend: &FirecrackerBackend,
    runtime: &mut SandboxRuntime,
    config: &RuntimeConfigV1,
    parent_layers: &[PathBuf],
    parent: &SandboxHandle,
    op_id: &OperationId,
    state_dir: &Path,
    commit: Hash,
    record: &PendingCheckpointRecord,
    runtime_compat: &RuntimeCompat,
) -> u64 {
    let started = Instant::now();
    runtime.join_seed_build();
    drop(runtime.storage_seed.take());
    if let Err(error) = backend.retire_unreferenced_families() {
        eprintln!("agentvfs: failed to retire an unreferenced execution family: {error}");
    }
    let config = config.clone();
    let parent_layers = parent_layers.to_vec();
    let record = record.clone();
    let runtime_compat = runtime_compat.clone();
    let parent = parent.clone();
    let op_id = op_id.clone();
    let state_dir = state_dir.to_path_buf();
    let build_checkpoint = CheckpointRef {
        commit,
        manifest: Some(record.manifest),
        generation: parent.generation,
    };
    let shared = match backend.shared_storage(&config, &parent_layers) {
        Ok(shared) => shared,
        Err(error) => {
            eprintln!("agentvfs: shared storage initialization failed: {error}");
            return elapsed_us(started).max(1);
        }
    };
    runtime.seed_build = Some(SeedBuild {
        checkpoint: build_checkpoint.clone(),
        store: config.store.clone(),
        parent_layers: parent_layers.clone(),
        handle: Some(std::thread::spawn(move || {
            let build_started = Instant::now();
            let mut seed = StorageSeed::prepare(
                shared,
                &config,
                &parent_layers,
                &parent,
                &op_id,
                &state_dir,
                commit,
                &record,
                &runtime_compat,
            )?;
            seed.build_us = elapsed_us(build_started).max(1);
            Ok(seed)
        })),
    });
    elapsed_us(started).max(1)
}

fn run_live_checkpoint(
    backend: &FirecrackerBackend,
    runtime: &mut SandboxRuntime,
    live_call: &LiveCheckpointCall<'_>,
    observer: &mut dyn LiveTransactionObserver,
) -> Result<BackendLiveCheckpointOutcome, RuntimeError> {
    let call = &live_call.call;
    let config = call.config;
    let paths = call.paths;
    let media = sandbox_media_paths(config);
    let _fc = config
        .firecracker
        .as_ref()
        .ok_or_else(|| invalid("live_deferred backend requires firecracker settings"))?;
    let nydusd_handle = runtime
        .nydusd
        .ok_or_else(|| invalid("nydusd process is not running"))?;
    let fc_handle = runtime
        .firecracker
        .ok_or_else(|| invalid("firecracker process is not running"))?;
    runtime.ensure_alive(nydusd_handle)?;
    runtime.ensure_alive(fc_handle)?;
    let fc_identity = fc_identity_of(&fc_handle);
    let operation_timeout = config.timeouts.operation_ms;
    let land_timeout = config.timeouts.land_ms;
    let capture_timeouts = CaptureTimeouts::from_runtime_config(config);
    let memsnap_binary = resolve_memsnap_binary(config)?;
    let mem_size = firecracker_mem_bytes(config)?;
    let work_dir = config.sandbox_dir.clone();
    let fc_api = runtime.fc_api_socket.clone();
    let nydusd_api = paths.nydusd_api_socket.clone();
    let parent_layers = config_parent_store_layers(config, call.parent_store_layers);
    let memory_base = live_call.memory_base;
    let is_root = memory_base.is_none();
    let dirty_mode = config
        .mem
        .dirty
        .ok_or_else(|| invalid("live_deferred checkpoint requires mem.dirty policy"))?;
    let mut timings = CheckpointTimings::default();
    let total_started = Instant::now();
    let mut progress = LiveTxProgress::new();

    let quiesce_started = Instant::now();
    let quiesce = match quiesce_guest_before_checkpoint(runtime, config, call.op_id) {
        Ok(quiesce) => quiesce,
        Err(error) => {
            abort_live_generation(runtime, config, paths, &media);
            observer.resume_fence(false);
            return Err(error);
        }
    };
    timings.quiesce_us = elapsed_us(quiesce_started).max(1);
    progress.quiesce = Some(quiesce);
    let pause_seq = runtime.capture_seq.wrapping_add(1).max(1);

    let result = (|| -> Result<BackendLiveCheckpointOutcome, RuntimeError> {
        let pause_started = Instant::now();
        progress.pause_attempted = true;
        runtime.vm_paused = true;
        if let Some(cow) = &runtime.cow {
            cow.mark_paused()
                .map_err(|error| invalid(format!("mark COW checkpoint pause: {error}")))?;
            let blocked = usize::from(
                config
                    .firecracker
                    .as_ref()
                    .expect("COW requires Firecracker settings")
                    .vcpu_count,
            );
        fc_call_empty(
            &fc_api,
            "PATCH",
            "/vm",
                Some(&json!({"state": "CowPause", "blocked_vcpus": blocked})),
                operation_timeout,
                "firecracker-cow-checkpoint-pause",
            )?;
        }
        fc_call_empty(
            &fc_api,
            "PATCH",
            "/vm",
            Some(
                &json!({"state": (if runtime.cow.is_some() { "CowCheckpointPause" } else { "Paused" })}),
            ),
            operation_timeout,
            "firecracker-pause",
        )?;
        if let Some(cow) = &runtime.cow {
            cow.freeze(Duration::from_millis(operation_timeout))
                .map_err(|error| invalid(format!("freeze COW checkpoint: {error}")))?;
        }
        let paused_at_ns = monotonic_now_ns();
        progress.paused = true;
        runtime.capture_seq = pause_seq;
        timings.pause_us = elapsed_us(pause_started);
        let temp_vmstate = config.sandbox_dir.join(format!("snap-{pause_seq}.vmstate"));
        let _ = fs::remove_file(&temp_vmstate);
        progress.temp_vmstate = Some(temp_vmstate.clone());
        fc_call_empty(
            &fc_api,
            "PUT",
            "/snapshot/create",
            Some(&json!({
                "snapshot_path": path_string(&temp_vmstate),
                "snapshot_type": "Diff",
            })),
            operation_timeout,
            "firecracker-snapshot-create",
        )?;
        let prep_started = Instant::now();
        let prepared = runtime_prepare_checked(&nydusd_api, &config.branch, operation_timeout)?;
        timings.prepare_fs_us = elapsed_us(prep_started);

        if is_root {
            let mode = dirty_mode;
            let capture_started = Instant::now();
            let verified =
                match capture_root_live(&crate::sandbox_runtime_capture::RootCaptureRequest {
                operation_id: call.op_id.clone(),
                identity: fc_identity,
                pause_seq,
                paused_at_ns,
                mem_size,
                fs_root: prepared.tree,
                vmstate: temp_vmstate.clone(),
                store: config.store.clone(),
                memsnap_binary: memsnap_binary.clone(),
                work_dir: work_dir.clone(),
                dirty_mode: mode,
                timeouts: capture_timeouts,
                hash_threads: None,
                    stderr_log: Some(capture_stderr_log_path(
                        config,
                        call.op_id.as_str(),
                        pause_seq,
                    )),
            }) {
                Ok(capture) => capture,
                Err(RootCaptureError::Rejected(rejection)) => {
                    return Err(rejection.to_runtime_error())
                }
                    Err(RootCaptureError::Capture(error)) => return Err(error.to_runtime_error()),
            };
            timings.capture_us = elapsed_us(capture_started);
            let manifest = verified.manifest();
            let canonical = canonical_vmstate_path(config, &manifest);
            fs::rename(&temp_vmstate, &canonical)
                .map_err(|error| state_io(&canonical, "rename root vmstate", error))?;
            progress.temp_vmstate = None;
            progress.canonical = Some((canonical.clone(), quiesce_sidecar_path(config, &manifest)));
            let _sidecar = write_quiesce_sidecar(config, &manifest, quiesce)?;
            let meta = verified.meta().clone();
            let record = pending_record_from_meta(
                call.op_id,
                true,
                &prepared,
                &meta,
                canonical,
                config,
                FetchState::NotIssued,
                None,
                quiesce,
            );
            persist_pending_record(observer, &mut progress, &record)?;
            progress.capture = Some(RetainedLiveCapture::Root(Box::new(verified)));
            if mode == DirtyMode::Union {
                let settle_started = Instant::now();
                let settle = progress
                    .capture
                    .as_mut()
                    .expect("capture set")
                    .settle_dirty_baseline(&fc_api, Some(operation_timeout));
                match settle {
                    Ok(_log) => {
                        timings.dirty_fetch_us = elapsed_us(settle_started);
                        let mut updated = progress.pending.clone().expect("pending set");
                        updated.dirty_fetch = FetchState::Issued;
                        observer.dirty_fetch_updated(FetchState::Issued);
                        persist_pending_record(observer, &mut progress, &updated)?;
                    }
                    Err(CaptureError::DirtyFetch {
                        detail,
                        uncertain: false,
                    }) => {
                        // Fetch was not issued: discard the root capture,
                        // clear pending, and let the generic pre-fetch
                        // resume fence return the VM to Running.
                        if let Some(mut capture) = progress.capture.take() {
                            capture.discard_before_land(Some(capture_timeouts.abort_ms));
                        }
                        if let Some((vmstate, sidecar)) = progress.canonical.take() {
                            let _ = fs::remove_file(&vmstate);
                            let _ = fs::remove_file(&sidecar);
                        }
                        progress.pending = None;
                        progress.dirty_fetch = FetchState::NotIssued;
                        observer.dirty_fetch_updated(FetchState::NotIssued);
                        observer.pending_cleared()?;
                        return Err(RuntimeError::DirtyTrackingUnavailable { detail });
                    }
                    Err(other) => {
                        let mapped = other.to_runtime_error();
                        timings.dirty_fetch_us = elapsed_us(settle_started);
                        let mut updated = progress.pending.clone().expect("pending set");
                        updated.dirty_fetch = FetchState::Uncertain;
                        updated.blocked_subsequent_boundaries = true;
                        observer.dirty_fetch_updated(FetchState::Uncertain);
                        persist_pending_record(observer, &mut progress, &updated)?;
                        let _gate = progress
                            .capture
                            .as_mut()
                            .expect("capture set")
                            .resume_gate_retained_capture_after_dirty_failure()
                            .map_err(|error| error.to_runtime_error())?;
                        if checked_resume_with_record(
                            runtime,
                            config,
                            &mut updated,
                            observer,
                            &mut progress,
                            "firecracker-resume-retained",
                        )
                        .is_ok()
                        {
                            complete_guest_release(
                                runtime,
                                config,
                                Some(quiesce),
                                &mut updated,
                                observer,
                                &mut progress,
                            )?;
                            progress.vm_resumed = true;
                        }
                        return Err(mapped);
                    }
                }
            }
        } else {
            let base = memory_base.expect("non-root has memory base");
            // The committed memory base already supplies the flatten-policy
            // depth. capture_diff_live revalidates the actual parent head and
            // derives the new manifest depth before spawning the capture.
            let parent_depth = base.depth;
            let mut dirty_log = None;
            if dirty_mode == DirtyMode::Union && runtime.cow.is_none() {
                let fetch_started = Instant::now();
                progress.dirty_fetch = FetchState::Issued;
                observer.dirty_fetch_updated(FetchState::Issued);
                match fetch_guest_dirty_log(&fc_api, mem_size, capture_timeouts.dirty_fetch_ms) {
                    Ok(log) => {
                        dirty_log = Some(log);
                        timings.dirty_fetch_us = elapsed_us(fetch_started);
                    }
                    Err(error) => {
                        let mapped = error.to_runtime_error();
                        if matches!(
                            error,
                            CaptureError::DirtyFetch {
                                uncertain: false,
                                ..
                            }
                        ) {
                            progress.dirty_fetch = FetchState::NotIssued;
                            observer.dirty_fetch_updated(FetchState::NotIssued);
                        } else {
                            progress.dirty_fetch = FetchState::Uncertain;
                            observer.dirty_fetch_updated(FetchState::Uncertain);
                        }
                        return Err(mapped);
                    }
                }
            }
            let mut cow_dirty_log = None;
            if dirty_mode == DirtyMode::Union {
                if let Some(cow) = &runtime.cow {
                    let body = cow
                        .dirty_log_json()
                        .map_err(|error| invalid(format!("read COW upper bitmap: {error}")))?;
                    dirty_log = Some(
                        DirtyUnionLog::parse(&body, Some(mem_size))
                            .map_err(|error| error.to_runtime_error())?,
                    );
                    cow_dirty_log = Some(body);
                }
            }
            if config.mem.prefault == Some(PrefaultMode::Required) {
                let pf_started = Instant::now();
                let outcome = run_prefault_plan_with_clean_proof(&PrefaultRequest {
                    operation_id: call.op_id.clone(),
                    identity: fc_identity,
                    mem_size,
                    parent_manifest: base.manifest,
                    store: config.store.clone(),
                    parent_stores: parent_layers.clone(),
                    memsnap_binary: memsnap_binary.clone(),
                    work_dir: work_dir.clone(),
                    timeouts: capture_timeouts,
                    options: PrefaultOptions::default(),
                    stderr_log: Some(prefault_stderr_log_path(
                        config,
                        call.op_id.as_str(),
                        pause_seq,
                    )),
                })
                .map_err(|error| error.to_runtime_error())?;
                // M24's validated outcome path: clean proof requires an
                // empty plan; swap-in-use requires a non-empty applied plan;
                // missing/malformed proof markers and mismatched pairs fail
                // closed.
                apply_prefault_outcome(&fc_api, &outcome, operation_timeout)
                    .map_err(|error| error.to_runtime_error())?;
                timings.prefault_us = elapsed_us(pf_started);
            }
            let sparse_enabled = config.mem.sparse.unwrap_or(true);
            let flatten_every = config.mem.flatten_every.unwrap_or(DEFAULT_FLATTEN_EVERY);
            let flatten = !sparse_enabled
                || (flatten_every > 0 && parent_depth >= flatten_every)
                || parent_depth.saturating_add(1) > MAX_PARENT_CHAIN_DEPTH;
            let shape = if flatten {
                DiffManifestShape::DenseFlatten
            } else {
                DiffManifestShape::Sparse
            };
            let capture_started = Instant::now();
            let capture_request = DiffCaptureRequest {
                operation_id: call.op_id.clone(),
                identity: fc_identity,
                pause_seq,
                mem_size,
                fs_root: prepared.tree,
                vmstate: temp_vmstate.clone(),
                store: config.store.clone(),
                memsnap_binary: memsnap_binary.clone(),
                work_dir: work_dir.clone(),
                parent_manifest: base.manifest,
                parent_stores: parent_layers.clone(),
                shape,
                dirty_mode,
                dirty_log,
                timeouts: capture_timeouts,
                hash_threads: None,
                stderr_log: Some(capture_stderr_log_path(
                    config,
                    call.op_id.as_str(),
                    pause_seq,
                )),
            };
            let capture = if let Some(cow) = &runtime.cow {
                capture_diff_live_cow(&capture_request, cow)
            } else {
                capture_diff_live(&capture_request)
            }
            .map_err(|error| error.to_runtime_error())?;
            timings.capture_us = elapsed_us(capture_started);
            let manifest = capture.artifact_ref().manifest;
            let canonical = canonical_vmstate_path(config, &manifest);
            fs::rename(&temp_vmstate, &canonical)
                .map_err(|error| state_io(&canonical, "rename diff vmstate", error))?;
            progress.temp_vmstate = None;
            progress.canonical = Some((canonical.clone(), quiesce_sidecar_path(config, &manifest)));
            let _sidecar = write_quiesce_sidecar(config, &manifest, quiesce)?;
            let meta = capture.meta().clone();
            if let (Some(cow), Some(body)) = (&runtime.cow, cow_dirty_log.as_deref()) {
                let upper = cow
                    .upper()
                    .metadata()
                    .map_err(|error| invalid(format!("stat COW capture upper: {error}")))?;
                write_cow_capture_sidecar(
                    config,
                    &manifest,
                    base.manifest,
                    mem_size,
                    &upper,
                    body,
                )?;
            }
            let dirty_fetch = if dirty_mode == DirtyMode::Union {
                FetchState::Issued
            } else {
                FetchState::NotIssued
            };
            let record = pending_record_from_meta(
                call.op_id,
                false,
                &prepared,
                &meta,
                canonical,
                config,
                dirty_fetch,
                Some(base.manifest),
                quiesce,
            );
            persist_pending_record(observer, &mut progress, &record)?;
            progress.capture = Some(RetainedLiveCapture::Diff(Box::new(capture)));
        }

        if let Some(cow) = &runtime.cow {
            cow.unfreeze(Duration::from_millis(operation_timeout))
                .map_err(|error| invalid(format!("unfreeze COW checkpoint: {error}")))?;
        }
        // Shared resume -> land -> publish. The capture's resume gate must be
        // acquired while paused (root union requires the settled baseline).
        progress
            .capture
            .as_mut()
            .expect("capture set")
            .resume_gate()
            .map_err(|error| error.to_runtime_error())?;
        let resume_started = Instant::now();
        let mut record = progress.pending.clone().expect("pending set");
        checked_resume_with_record(
            runtime,
            config,
            &mut record,
            observer,
            &mut progress,
            "firecracker-resume",
        )?;
        if let Some(cow) = &runtime.cow {
            cow.mark_resumed()
                .map_err(|error| invalid(format!("mark COW checkpoint resumed: {error}")))?;
        }
        complete_guest_release(
            runtime,
            config,
            Some(quiesce),
            &mut record,
            observer,
            &mut progress,
        )?;
        timings.resume_us = elapsed_us(resume_started);
        progress.vm_resumed = true;

        let land_started = Instant::now();
        let artifact = record.artifact_ref();
        let landed = {
            let capture = progress.capture.as_mut().expect("capture set");
            capture.land_for_publication(&artifact, Some(land_timeout))
        };
        match landed {
            Ok(_receipt) => {
                record.state = PendingState::Landed;
                record.capture_retained = false;
                record.detail = None;
                persist_pending_record(observer, &mut progress, &record)?;
                progress.capture = None;
                timings.land_us = elapsed_us(land_started);
            }
            Err(error) => {
                let mapped = error.to_runtime_error();
                let state = match &error {
                    CaptureError::LandFailed { .. } | CaptureError::Manifest { .. } => {
                        PendingState::Lost
                    }
                    _ => PendingState::Uncertain,
                };
                record.state = state;
                record.capture_retained = false;
                record.detail = Some(error.to_string());
                let _ = persist_pending_record(observer, &mut progress, &record);
                progress.capture = None;
                return Err(mapped);
            }
        }

        let publish_started = Instant::now();
        let compat = runtime_compat_for_config(config)?;
        let prepared_for_publish = PreparedRuntimeFs {
            tree: record.tree,
            expected_old: record.expected_old,
        };
        let published = match publish_runtime_checkpoint(
            config,
            &nydusd_api,
            &parent_layers,
            &prepared_for_publish,
            &record.manifest,
            &compat,
            operation_timeout,
        ) {
            Ok(published) => published,
            Err(error) => {
                record.state = PendingState::Landed;
                record.capture_retained = false;
                record.detail = Some(error.to_string());
                let _ = persist_pending_record(observer, &mut progress, &record);
                return Err(error);
            }
        };
        timings.publish_us = elapsed_us(publish_started);
        timings.total_us = elapsed_us(total_started);
        let (processes_running, processes) = runtime.process_records(paths)?;
        if !processes_running {
            return Err(RuntimeError::ChildExited {
                child: u64::from(fc_handle.identity.pid),
                status: 0,
            });
        }
        let lineage_advanced = !call.committed_checkpoints.iter().any(|checkpoint| {
            checkpoint.commit == published.commit && checkpoint.manifest == Some(record.manifest)
            });
        Ok(BackendLiveCheckpointOutcome {
            commit: published.commit,
            tree_root: published.tree,
            manifest: record.manifest,
            manifest_depth: record.manifest_depth,
            runtime_compat: compat,
            timings: timings.clone(),
            lineage_advanced,
            processes,
        })
    })();

    match result {
        Ok(mut outcome) => {
            if let Some(GuestQuiesce::ParkedGo { seq }) = progress.quiesce {
                runtime.mark_parked_boundary_used(seq);
            }
            runtime.memory_base = Some(CheckpointMemoryBase {
                manifest: outcome.manifest,
                depth: outcome.manifest_depth,
            });
            let seed_us = refresh_storage_seed(
                backend,
                runtime,
                config,
                &parent_layers,
                call.handle,
                call.op_id,
                &call.paths.state_dir,
                outcome.commit,
                progress.pending.as_ref().expect("published pending record"),
                &outcome.runtime_compat,
            );
            outcome.timings.fork_seed_us = seed_us;
            outcome.timings.total_us = elapsed_us(total_started);
            Ok(outcome)
        }
        Err(error) => handle_live_checkpoint_error(
            runtime,
            config,
            paths,
            &media,
            &mut progress,
            observer,
            error,
        ),
    }
}

fn run_land_pending(
    backend: &FirecrackerBackend,
    runtime: &mut SandboxRuntime,
    call: &BackendCall<'_>,
    pending: &PendingCheckpointRecord,
    force: bool,
    observer: &mut dyn LiveTransactionObserver,
) -> Result<BackendLiveCheckpointOutcome, RuntimeError> {
    let config = call.config;
    let paths = call.paths;
    pending.validate()?;
    if pending.operation_id != *call.op_id {
        return Err(RuntimeError::OperationIdMismatch {
            expected: pending.operation_id.clone(),
            actual: call.op_id.clone(),
        });
    }
    let parent_layers = config_parent_store_layers(config, call.parent_store_layers);
    let operation_timeout = config.timeouts.operation_ms;
    let land_timeout = config.timeouts.land_ms;
    let artifact = pending.artifact_ref();
    let expectation = pending_expectation(pending);
    let media = sandbox_media_paths(config);
    let mut record = pending.clone();
    if record.quiesce.is_none() {
        if let Some(quiesce) = read_quiesce_sidecar(config, &record.manifest)? {
            record.quiesce = Some(guest_quiesce_to_pending(quiesce));
        }
    }
    let mut progress = LiveTxProgress::new();
    progress.dirty_fetch = pending.dirty_fetch;
    progress.pending = Some(pending.clone());
    let mut timings = CheckpointTimings::default();
    let total_started = Instant::now();

    if matches!(
        record.state,
        PendingState::Captured | PendingState::Uncertain
    ) {
        let manifest_already_valid = matches!(record.state, PendingState::Uncertain)
            && validate_landed_manifest_layered(&record.store, &parent_layers, &expectation)
                .is_ok();
        if manifest_already_valid {
            fence_land_release(
                runtime,
                config,
                paths,
                &media,
                &mut record,
                observer,
                &mut progress,
            )?;
            runtime.retained_capture.take();
            record.state = PendingState::Landed;
            record.capture_retained = false;
            record.detail = None;
            persist_pending_record(observer, &mut progress, &record)?;
        } else if runtime.retained_capture.is_some() {
            if runtime
                .retained_capture
                .as_ref()
                .expect("checked")
                .artifact_ref()
                != artifact
            {
                return Err(RuntimeError::InvalidRequest {
                    reason: "retained capture does not match the pending operation artifact".into(),
                });
            }
            fence_land_release(
                runtime,
                config,
                paths,
                &media,
                &mut record,
                observer,
                &mut progress,
            )?;
            if runtime
                .retained_capture
                .as_ref()
                .is_some_and(|capture| !capture.is_resumed())
            {
                return Err(invalid(
                    "retained capture is not marked resumed after the land release fence",
                ));
            }
            let land_started = Instant::now();
            let landed = runtime
                .retained_capture
                .as_mut()
                .expect("capture retained")
                .land(&artifact, force, Some(land_timeout));
            match landed {
                Ok(_receipt) => {
                    record.state = PendingState::Landed;
                    record.capture_retained = false;
                    record.detail = None;
                    persist_pending_record(observer, &mut progress, &record)?;
                    runtime.retained_capture = None;
                    timings.land_us = elapsed_us(land_started);
                }
                Err(error) => {
                    let mapped = error.to_runtime_error();
                    let state = match &error {
                        CaptureError::LandFailed { .. } | CaptureError::Manifest { .. } => {
                            PendingState::Lost
                        }
                        _ => PendingState::Uncertain,
                    };
                    record.state = state;
                    record.capture_retained = false;
                    record.detail = Some(error.to_string());
                    let _ = persist_pending_record(observer, &mut progress, &record);
                    runtime.retained_capture = None;
                    return Err(mapped);
                }
            }
        } else {
            match validate_landed_manifest_layered(&record.store, &parent_layers, &expectation) {
                Ok(_) => {
                    fence_land_release(
                        runtime,
                        config,
                        paths,
                        &media,
                        &mut record,
                        observer,
                        &mut progress,
                    )?;
                    record.state = PendingState::Landed;
                    record.capture_retained = false;
                    record.detail = None;
                    persist_pending_record(observer, &mut progress, &record)?;
                }
                Err(_) => {
                    record.state = PendingState::Lost;
                    record.capture_retained = false;
                    record.detail = Some(
                        "pending capture artifact is not landed in the store and no retained capture exists"
                            .into(),
                    );
                    let _ = persist_pending_record(observer, &mut progress, &record);
                    observer.resume_fence(false);
                    abort_live_generation(runtime, config, paths, &media);
                    return Err(RuntimeError::LandFailed {
                        store_consistent: StoreConsistent,
                    });
                }
            }
        }
    } else if record.state == PendingState::Landed {
        if let Err(error) =
            validate_landed_manifest_layered(&record.store, &parent_layers, &expectation)
        {
            record.state = PendingState::Lost;
            record.capture_retained = false;
            record.detail = Some(error.to_string());
            let _ = persist_pending_record(observer, &mut progress, &record);
            observer.resume_fence(false);
            abort_live_generation(runtime, config, paths, &media);
            return Err(error.to_runtime_error());
        }
        fence_land_release(
            runtime,
            config,
            paths,
            &media,
            &mut record,
            observer,
            &mut progress,
        )?;
        record.capture_retained = false;
        persist_pending_record(observer, &mut progress, &record)?;
    } else {
        return Err(RuntimeError::InvalidRequest {
            reason: "pending capture artifact is invalidated, lost, or missing; stop and restore the last published checkpoint or start a new swap-safe root".into(),
        });
    }
    let publish_started = Instant::now();
    let compat = runtime_compat_for_config(config)?;
    let prepared = PreparedRuntimeFs {
        tree: record.tree,
        expected_old: record.expected_old,
    };
    let published = match publish_runtime_checkpoint(
        config,
        &paths.nydusd_api_socket,
        &parent_layers,
        &prepared,
        &record.manifest,
        &compat,
        operation_timeout,
    ) {
        Ok(published) => published,
        Err(error) => {
            record.state = PendingState::Landed;
            record.capture_retained = false;
            record.detail = Some(error.to_string());
            let _ = persist_pending_record(observer, &mut progress, &record);
            return Err(error);
        }
    };
    timings.publish_us = elapsed_us(publish_started);
    timings.total_us = elapsed_us(total_started);
    let (processes_running, processes) = runtime.process_records(paths)?;
    if !processes_running {
        let child = runtime
            .firecracker
            .map(|handle| u64::from(handle.identity.pid))
            .unwrap_or(0);
        return Err(RuntimeError::ChildExited { child, status: 0 });
    }
    let lineage_advanced = !call.committed_checkpoints.iter().any(|checkpoint| {
        checkpoint.commit == published.commit && checkpoint.manifest == Some(record.manifest)
        });
    if let Some(quiesce) = record.quiesce {
        if quiesce.kind == PendingQuiesceKind::ParkedGo {
            runtime.mark_parked_boundary_used(quiesce.seq);
        }
    }
    runtime.memory_base = Some(CheckpointMemoryBase {
        manifest: record.manifest,
        depth: record.manifest_depth,
    });
    let seed_us = refresh_storage_seed(
        backend,
        runtime,
        config,
        &parent_layers,
        call.handle,
        call.op_id,
        &call.paths.state_dir,
        published.commit,
        &record,
        &compat,
    );
    timings.fork_seed_us = seed_us;
    timings.total_us = elapsed_us(total_started);
    Ok(BackendLiveCheckpointOutcome {
        commit: published.commit,
        tree_root: published.tree,
        manifest: record.manifest,
        manifest_depth: record.manifest_depth,
        runtime_compat: compat,
        timings,
        lineage_advanced,
        processes,
    })
}

/// Runtime-less same-artifact land/publish retry after a real daemon
/// restart: there is no in-memory FC/nydusd runtime to publish through, so
/// validate the captured manifest already landed in the store, reconstruct a
/// temporary sole-writer nydusd just for `runtime/publish`, kill it with
/// SIGKILL (no SIGTERM checkpoint side effect), and return stopped process
/// records. Never fabricates a manifest or commit.
fn run_land_pending_runtime_less(
    call: &BackendCall<'_>,
    pending: &PendingCheckpointRecord,
    force: bool,
    observer: &mut dyn LiveTransactionObserver,
) -> Result<BackendLiveCheckpointOutcome, RuntimeError> {
    let _ = force;
    let config = call.config;
    let paths = call.paths;
    pending.validate()?;
    if pending.operation_id != *call.op_id {
        return Err(RuntimeError::OperationIdMismatch {
            expected: pending.operation_id.clone(),
            actual: call.op_id.clone(),
        });
    }
    let parent_layers = config_parent_store_layers(config, call.parent_store_layers);
    let expectation = pending_expectation(pending);
    let mut record = pending.clone();
    let mut progress = LiveTxProgress::new();
    progress.dirty_fetch = pending.dirty_fetch;
    progress.pending = Some(pending.clone());
    let mut timings = CheckpointTimings::default();
    let total_started = Instant::now();
    match record.state {
        PendingState::Captured | PendingState::Uncertain => {
            match validate_landed_manifest_layered(&record.store, &parent_layers, &expectation) {
                Ok(_) => {
                    record.state = PendingState::Landed;
                    record.capture_retained = false;
                    record.detail = None;
                    persist_pending_record(observer, &mut progress, &record)?;
                }
                Err(_) => {
                    record.state = PendingState::Lost;
                    record.capture_retained = false;
                    record.detail = Some(
                        "pending capture artifact is not landed in the store and no retained capture exists"
                            .into(),
                    );
                    let _ = persist_pending_record(observer, &mut progress, &record);
                    return Err(RuntimeError::LandFailed {
                        store_consistent: StoreConsistent,
                    });
                }
            }
        }
        PendingState::Landed => {
            if validate_landed_manifest_layered(&record.store, &parent_layers, &expectation)
                .is_err()
            {
                record.state = PendingState::Lost;
                record.capture_retained = false;
                record.detail =
                    Some("landed pending manifest failed validation after restart".into());
                let _ = persist_pending_record(observer, &mut progress, &record);
                return Err(RuntimeError::LandFailed {
                    store_consistent: StoreConsistent,
                });
            }
            record.capture_retained = false;
            persist_pending_record(observer, &mut progress, &record)?;
        }
        PendingState::Invalidated | PendingState::Lost => {
            return Err(RuntimeError::InvalidRequest {
                reason: "pending capture artifact is invalidated, lost, or missing; stop and restore the last published checkpoint or start a new swap-safe root".into(),
            });
        }
    }

    validate_backend_config(config)?;
    let media = sandbox_media_paths(config);
    let sources = resolve_nydusd_sources(config)?;
    require_executable(&config.nydusd.binary, "nydusd binary")?;
    require_file(&sources.bootstrap, "nydusd bootstrap")?;
    require_dir(&sources.blobs_dir, "nydusd blobs_dir")?;
    probe_store_writer_lock(&config.store)?;
    cleanup_stale_sockets_for_create(paths)?;
    fs::create_dir_all(&config.sandbox_dir)
        .map_err(|error| state_io(&config.sandbox_dir, "create sandbox_dir", error))?;
    fs::create_dir_all(&config.socket_dir)
        .map_err(|error| state_io(&config.socket_dir, "create socket_dir", error))?;
    fs::create_dir_all(&sources.cache_dir)
        .map_err(|error| state_io(&sources.cache_dir, "create cache_dir", error))?;
    write_nydusd_config_with_options(config, &media.nydusd_config, None, &parent_layers)?;
    let spec = nydusd_process_spec(config, paths)?;
    let mut runtime = SandboxRuntime::new(
        media.guest_log.clone(),
        paths.vhost_socket.clone(),
        paths.firecracker_api_socket.clone(),
        media.firecracker_log.clone(),
        media.fifo.clone(),
    );
    let nydusd_handle = runtime
        .supervisor
        .spawn(&spec)
        .map_err(RuntimeError::from)?;
    runtime.nydusd = Some(nydusd_handle);
    let temp_identity = nydusd_handle.identity;
    let cleanup_temp = |runtime: &mut SandboxRuntime| {
        if let Some(handle) = runtime.nydusd.take() {
            let _ = runtime
                .supervisor
                .kill(handle, config.kill_escalation.kill_grace_ms);
        }
        runtime.fifo.take();
        let _ = cleanup_sandbox_files(paths, &media);
        let _ = wait_writer_lock_free(
            &config.store,
            Duration::from_millis(config.kill_escalation.kill_grace_ms.clamp(100, 5_000)),
        );
    };
    let ready_timeout = config.timeouts.ready_ms;
    let probe_timeout = ready_timeout.clamp(50, 500);
    let policy = ReadyPolicy::new(ready_timeout, "nydusd-land-ready").with_poll_interval_ms(20);
    let vhost = paths.vhost_socket.clone();
    let api = paths.nydusd_api_socket.clone();
    let branch = config.branch.clone();
    let ready = runtime
        .supervisor
        .wait_ready_with(nydusd_handle, &policy, |_| {
        if !is_socket_file(&vhost) || !is_socket_file(&api) {
            return false;
        }
        match unix_http_checked_json(
            &api,
            "GET",
            "/api/v2/agentvfs/status",
            None,
            probe_timeout,
        ) {
            Ok(value) => value.get("branch").and_then(Value::as_str) == Some(branch.as_str()),
            Err(_) => false,
        }
    });
    if let Err(error) = ready {
        let stderr_tail = read_log_tail(&media.nydusd_stderr_log, 4096);
        let log_tail = read_log_tail(&media.nydusd_log, 4096);
        let detail = format!("{stderr_tail}\n{log_tail}");
        cleanup_temp(&mut runtime);
        if detail.contains("already has a live writer") {
            return Err(RuntimeError::WriterLeaseHeld {
                detail: format!("nydusd refused store writer.lock during land: {detail}"),
            });
        }
        return Err(RuntimeError::from(error));
    }
    let status = match fetch_nydusd_status(
        &paths.nydusd_api_socket,
        ready_timeout,
        "nydusd-land-status",
    ) {
        Ok(status) => status,
        Err(error) => {
            cleanup_temp(&mut runtime);
            return Err(error);
        }
    };
    if status.branch != config.branch {
        cleanup_temp(&mut runtime);
        return Err(invalid(format!(
            "nydusd mounted branch {:?}, expected {:?}",
            status.branch, config.branch
        )));
    }
    let compat = match runtime_compat_for_config(config) {
        Ok(compat) => compat,
        Err(error) => {
            cleanup_temp(&mut runtime);
            return Err(error);
        }
    };
    let publish_started = Instant::now();
    let prepared = PreparedRuntimeFs {
        tree: record.tree,
        expected_old: record.expected_old,
    };
    let published = match publish_runtime_checkpoint(
        config,
        &paths.nydusd_api_socket,
        &parent_layers,
        &prepared,
        &record.manifest,
        &compat,
        config.timeouts.operation_ms,
    ) {
        Ok(published) => published,
        Err(error) => {
            record.state = PendingState::Landed;
            record.capture_retained = false;
            record.detail = Some(error.to_string());
            let _ = persist_pending_record(observer, &mut progress, &record);
            cleanup_temp(&mut runtime);
            return Err(error);
        }
    };
    timings.land_us = elapsed_us(total_started).max(1);
    timings.publish_us = elapsed_us(publish_started);
    timings.total_us = elapsed_us(total_started);
    cleanup_temp(&mut runtime);
    let persisted = read_persisted_processes(paths);
    let mut processes: Vec<ProcessRecord> = persisted.iter().map(stopped_from_record).collect();
    processes.push(
        ProcessRecord::new("nydusd", "nydusd", ProcessStateStatus::Stopped)
            .with_identity(temp_identity)
            .with_socket(paths.vhost_socket.clone()),
    );
    let lineage_advanced = !call.committed_checkpoints.iter().any(|checkpoint| {
        checkpoint.commit == published.commit && checkpoint.manifest == Some(record.manifest)
        });
    Ok(BackendLiveCheckpointOutcome {
        commit: published.commit,
        tree_root: published.tree,
        manifest: record.manifest,
        manifest_depth: record.manifest_depth,
        runtime_compat: compat,
        timings,
        lineage_advanced,
        processes,
    })
}

// ---------------------------------------------------------------------------
// Firecracker fs_only backend
// ---------------------------------------------------------------------------

type RuntimeKey = (String, u64);
type RuntimeCell = Arc<Mutex<SandboxRuntime>>;

/// Real Firecracker [`SandboxBackend`] built on the Phase 1 process
/// foundation, the vendored Pando nydusd / Firecracker binaries, the Phase 2
/// live-deferred single-sandbox transactions, and the Phase 3 pure-FC warm
/// pool / layered fork family boundaries.
type StorageContextMap = BTreeMap<(PathBuf, Vec<PathBuf>), Arc<SharedStorage>>;
type CowTemplateMap = BTreeMap<Hash, Arc<CowTemplate>>;

#[derive(Default)]
pub struct FirecrackerBackend {
    runtimes: Mutex<BTreeMap<RuntimeKey, RuntimeCell>>,
    families: Arc<FamilyRegistryMap>,
    pools: Mutex<BTreeMap<RuntimeKey, Arc<FcWarmPool>>>,
    retained_pins: Mutex<BTreeMap<RuntimeKey, Vec<LifetimeTargetPins>>>,
    storage_contexts: Mutex<StorageContextMap>,
    cow_templates: Mutex<CowTemplateMap>,
    cow_recovery: Mutex<()>,
}

impl Drop for FirecrackerBackend {
    fn drop(&mut self) {
        self.shutdown_internal();
    }
}

impl FirecrackerBackend {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of sandboxes with a live in-memory runtime entry (diagnostic
    /// for tests).
    pub fn tracked_runtime_count(&self) -> usize {
        lock_unpoisoned(&self.runtimes).len()
    }

    fn shared_storage(
        &self,
        config: &RuntimeConfigV1,
        parent_layers: &[PathBuf],
    ) -> Result<Arc<SharedStorage>, RuntimeError> {
        let key = (config.store.clone(), parent_layers.to_vec());
        if let Some(shared) = lock_unpoisoned(&self.storage_contexts).get(&key).cloned() {
            return Ok(shared);
        }
        let shared = Arc::new(SharedStorage::open(config, parent_layers)?);
        let mut contexts = lock_unpoisoned(&self.storage_contexts);
        Ok(contexts
            .entry(key)
            .or_insert_with(|| shared.clone())
            .clone())
    }

    fn cow_template(
        &self,
        config: &RuntimeConfigV1,
        parent_layers: &[PathBuf],
        manifest: &Hash,
    ) -> Result<Arc<CowTemplate>, RuntimeError> {
        if let Some(template) = lock_unpoisoned(&self.cow_templates).get(manifest).cloned() {
            return Ok(template);
        }
        let layers = open_memory_layers_read_only_cfg(&config.store, parent_layers)?;
        let (primary, parents) = layers
            .split_first()
            .ok_or_else(|| invalid("COW template requires a primary memory store"))?;
        let template = Arc::new(
            CowTemplate::build(primary, parents, manifest)
                .map_err(|error| invalid(format!("build COW template: {error}")))?,
        );
        let mut templates = lock_unpoisoned(&self.cow_templates);
        Ok(templates
            .entry(*manifest)
            .or_insert_with(|| template.clone())
            .clone())
    }

    fn key(handle: &crate::sandbox_runtime::SandboxHandle) -> RuntimeKey {
        (handle.sandbox_id.as_str().to_string(), handle.generation)
    }

    fn insert_runtime(
        &self,
        handle: &crate::sandbox_runtime::SandboxHandle,
        runtime: SandboxRuntime,
    ) {
        lock_unpoisoned(&self.runtimes).insert(Self::key(handle), Arc::new(Mutex::new(runtime)));
    }

    fn runtime(&self, handle: &crate::sandbox_runtime::SandboxHandle) -> Option<RuntimeCell> {
        lock_unpoisoned(&self.runtimes)
            .get(&Self::key(handle))
            .cloned()
    }

    fn remove_runtime(
        &self,
        handle: &crate::sandbox_runtime::SandboxHandle,
    ) -> Option<RuntimeCell> {
        lock_unpoisoned(&self.runtimes).remove(&Self::key(handle))
    }

    fn reinsert_runtime_cell(&self, key: RuntimeKey, cell: RuntimeCell) {
        lock_unpoisoned(&self.runtimes).insert(key, cell);
    }

    fn register_family(&self, family: &Arc<FamilyRuntime>) {
        lock_unpoisoned(&self.families)
            .insert(family.identity().serve_id.clone(), Arc::clone(family));
        family.register_registry(&self.families);
    }

    fn unregister_family(&self, family: &FamilyRuntime) {
        let mut families = lock_unpoisoned(&self.families);
        if families
            .get(&family.identity().serve_id)
            .is_some_and(|registered| Arc::as_ptr(registered) == std::ptr::from_ref(family))
        {
            families.remove(&family.identity().serve_id);
        }
    }

    fn retire_unreferenced_families(&self) -> Result<(), RuntimeError> {
        let families: Vec<Arc<FamilyRuntime>> =
            lock_unpoisoned(&self.families).values().cloned().collect();
        let mut first_error: Option<RuntimeError> = None;
        for family in families {
            match family.release_unreferenced() {
                Ok(true) => self.unregister_family(&family),
                Ok(false) => {}
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Release a runtime key's shared family reference only after its direct
    /// processes are confirmed reaped (runtime-absent recovery paths). A
    /// final-child release retries shutdown unless a seed retains the family;
    /// on failure the family keeps its held pins and the error is returned.
    fn release_family_references_for_runtime(&self, key: &RuntimeKey) -> Result<(), RuntimeError> {
        let families: Vec<Arc<FamilyRuntime>> =
            lock_unpoisoned(&self.families).values().cloned().collect();
        let mut first_error: Option<RuntimeError> = None;
        for family in families {
            if !family.has_ref(key) {
                continue;
            }
            match family.release_child(key) {
                Ok(true) => self.unregister_family(&family),
                Ok(false) => {}
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn cleanup_orphans_preserving_registered_families(
        &self,
        persisted: &[ProcessRecord],
        kill_grace_ms: u64,
    ) -> Result<(), RuntimeError> {
        let family_ids: BTreeSet<String> = lock_unpoisoned(&self.families).keys().cloned().collect();
        let direct: Vec<ProcessRecord> = persisted
            .iter()
            .filter(|record| {
                if record.role != "serve" {
                    return true;
                }
                record
                    .extra
                    .as_ref()
                    .and_then(|extra| extra["family_serve_id"].as_str())
                    .is_none_or(|serve_id| !family_ids.contains(serve_id))
            })
            .cloned()
            .collect();
        cleanup_orphan_records(&direct, None, kill_grace_ms)
    }

    fn retain_target_pins(
        &self,
        handle: &crate::sandbox_runtime::SandboxHandle,
        pins: Vec<LifetimeTargetPins>,
    ) {
        if pins.is_empty() {
            return;
        }
        lock_unpoisoned(&self.retained_pins)
            .entry(Self::key(handle))
            .or_default()
            .extend(pins);
    }

    fn drop_retained_target_pins(&self, handle: &crate::sandbox_runtime::SandboxHandle) {
        let pins = lock_unpoisoned(&self.retained_pins).remove(&Self::key(handle));
        drop(pins);
    }

    fn live_target_pin_owner_paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        let cells: Vec<RuntimeCell> = lock_unpoisoned(&self.runtimes).values().cloned().collect();
        for cell in cells {
            let runtime = lock_unpoisoned(&cell);
            if let Some(pins) = runtime.target_pins.as_ref() {
                paths.push(pins.owner_path().to_path_buf());
            }
            if let Some(seed) = runtime.storage_seed.as_ref() {
                if let Some(pins) = seed.pins.as_ref() {
                    paths.push(pins.owner_path().to_path_buf());
                }
            }
        }
        let families: Vec<Arc<FamilyRuntime>> =
            lock_unpoisoned(&self.families).values().cloned().collect();
        for family in families {
            paths.extend(family.held_owner_paths());
        }
        for pins in lock_unpoisoned(&self.retained_pins).values() {
            paths.extend(pins.iter().map(|pins| pins.owner_path().to_path_buf()));
        }
        paths
    }

    fn remove_recorded_target_pins_safe(
        &self,
        config: &RuntimeConfigV1,
        extra_exclude: &[&Path],
    ) -> Result<(), RuntimeError> {
        let live = self.live_target_pin_owner_paths();
        let mut excludes: Vec<&Path> = live.iter().map(PathBuf::as_path).collect();
        excludes.extend_from_slice(extra_exclude);
        remove_recorded_target_pins_except(config, &excludes)
    }

    fn release_family_after_direct_death(
        &self,
        family: Option<&Arc<FamilyRuntime>>,
        key: &RuntimeKey,
        pins: Option<LifetimeTargetPins>,
    ) -> FamilyPinRelease {
        let Some(family) = family else {
            drop(pins);
            return FamilyPinRelease::NoFamily;
        };
        if let Some(pins) = pins {
            family.hold_pins(vec![pins]);
        }
        match family.release_child(key) {
            Ok(true) => {
                self.unregister_family(family);
                FamilyPinRelease::FamilyStopped
            }
            Ok(false) => FamilyPinRelease::Shared,
            Err(error) => FamilyPinRelease::ShutdownFailed(error),
        }
    }

    fn spawn_family_serve_for_fork(
        &self,
        plan: &ForkFamilyPlan,
        family_config: FamilyServeConfig,
        children: &[ForkChildCall],
        child_pairs: &[ChildSocketPair],
        child_pins: &[Mutex<Option<LifetimeTargetPins>>],
    ) -> Result<Arc<FamilyRuntime>, RuntimeError> {
        let serve_id = plan.identity.serve_id.clone();
        let serve_log = family_config.log_path.clone();
        let post_spawn = |serve_handle: ProcessHandle| {
            persist_family_serve_for_children(
                children,
                child_pairs,
                plan.identity.manifest,
                serve_handle,
                &serve_id,
                &serve_log,
            )
        };
        let serve = match MemsnapFamilyServe::spawn_with_post_spawn_prevalidated(
            plan,
            family_config,
            post_spawn,
        ) {
            Ok(serve) => serve,
            Err(failure) => {
                let FamilyServeSpawnFailure {
                    error,
                    cleanup_confirmed,
                    cleanup_error,
                    serve,
                } = *failure;
                if let Some(partial) = serve {
                    if let Err(persist_error) = persist_family_serve_for_children(
                        children,
                        child_pairs,
                        plan.identity.manifest,
                        partial.handle(),
                        &serve_id,
                        &serve_log,
                    ) {
                        eprintln!(
                            "agentvfs: failed to persist retained family serve {serve_id} after spawn failure: {persist_error}"
                        );
                    }
                    if let Some(cleanup_error) = cleanup_error {
                        eprintln!(
                            "agentvfs: family serve {serve_id} spawn cleanup unconfirmed (confirmed={cleanup_confirmed}): {cleanup_error}; retaining all child lifetime pins"
                        );
                    }
                    self.retain_unconfirmed_family_spawn(
                        children,
                        child_pairs,
                        child_pins,
                        partial,
                    );
                } else if !cleanup_confirmed {
                    eprintln!(
                        "agentvfs: family serve {serve_id} spawn cleanup unconfirmed without a retained partial serve"
                    );
                }
                return Err(error);
            }
        };
        let refs: BTreeMap<RuntimeKey, PathBuf> = children
            .iter()
            .zip(child_pairs.iter())
            .map(|(child, pair)| (Self::key(&child.handle), pair.front.clone()))
            .collect();
        let family = Arc::new(FamilyRuntime::new(serve, refs));
        self.register_family(&family);
        Ok(family)
    }

    /// Retain a partial family serve whose cleanup after post-spawn/readiness
    /// failure could not be confirmed reaped. Every child's lifetime target
    /// pins move into the registered family owner (so they stay live-locked
    /// and their sidecars on disk), and each pre-created child runtime is
    /// linked to the shared family so Stop/Recover retries reaping through
    /// the normal child release path before dropping any pins.
    fn retain_unconfirmed_family_spawn(
        &self,
        children: &[ForkChildCall],
        child_pairs: &[ChildSocketPair],
        child_pins: &[Mutex<Option<LifetimeTargetPins>>],
        partial: MemsnapFamilyServe,
    ) -> Arc<FamilyRuntime> {
        let refs: BTreeMap<RuntimeKey, PathBuf> = children
            .iter()
            .zip(child_pairs.iter())
            .map(|(child, pair)| (Self::key(&child.handle), pair.front.clone()))
            .collect();
        let family = Arc::new(FamilyRuntime::new(partial, refs));
        let mut held = Vec::new();
        for slot in child_pins {
            if let Some(pins) = lock_unpoisoned(slot).take() {
                held.push(pins);
            }
        }
        family.hold_pins(held);
        self.register_family(&family);
        for (child, pair) in children.iter().zip(child_pairs.iter()) {
            if let Some(cell) = self.runtime(&child.handle) {
                let mut runtime = lock_unpoisoned(&cell);
                runtime.family = Some(Arc::clone(&family));
                runtime.family_serve_socket = Some(pair.front.clone());
            } else {
                match family.release_child(&Self::key(&child.handle)) {
                    Ok(true) => {
                        self.unregister_family(&family);
                    }
                    Ok(false) => {}
                    Err(error) => {
                        eprintln!(
                            "agentvfs: retained family serve {} for child {} unconfirmed on release: {error}; pins retained",
                            family.identity().serve_id,
                            child.handle.sandbox_id.as_str()
                        );
                    }
                }
            }
        }
        family
    }

    fn cleanup_uninstalled_live_runtime(
        &self,
        handle: &SandboxHandle,
        runtime: &mut SandboxRuntime,
        config: &RuntimeConfigV1,
        paths: &SandboxPaths,
        media: &SandboxMediaPaths,
        kill_grace_ms: u64,
    ) {
        runtime.join_seed_build();
        let nydusd_identity = runtime.nydusd.map(|handle| handle.identity);
        if kill_live_runtime_processes(runtime, config, kill_grace_ms).is_some() {
            if let Some(pins) = runtime.target_pins.take() {
                self.retain_target_pins(handle, vec![pins]);
            }
            if let Some(mut seed) = runtime.storage_seed.take() {
                if let Some(pins) = seed.pins.take() {
                    self.retain_target_pins(handle, vec![pins]);
                }
                drop(seed);
            }
            let _ = cleanup_runtime_effective_files(runtime, config, paths, media);
            return;
        }
        if let Some(identity) = nydusd_identity {
            remove_child_nydusd_pin(config, identity.pid);
        }
        drop(runtime.target_pins.take());
        drop(runtime.storage_seed.take());
        let _ = self.retire_unreferenced_families();
        let _ = cleanup_runtime_effective_files(runtime, config, paths, media);
        let _ = wait_writer_lock_free(&config.store, Duration::from_millis(kill_grace_ms.max(100)));
        let _ = self.remove_recorded_target_pins_safe(config, &[]);
    }

    fn ensure_pool(
        &self,
        handle: &SandboxHandle,
        config: &RuntimeConfigV1,
    ) -> Result<Option<Arc<FcWarmPool>>, RuntimeError> {
        let Some(pool_config) = pool_config_for(handle, config)? else {
            return Ok(None);
        };
        let key = Self::key(handle);
        if let Some(pool) = lock_unpoisoned(&self.pools).get(&key).cloned() {
            return Ok(Some(pool));
        }
        let pool = Arc::new(FcWarmPool::open(pool_config)?);
        let mut pools = lock_unpoisoned(&self.pools);
        if let Some(existing) = pools.get(&key).cloned() {
            drop(pools);
            let _ = pool.close();
            return Ok(Some(existing));
        }
        pools.insert(key, Arc::clone(&pool));
        Ok(Some(pool))
    }

    fn replenish_pool(
        &self,
        handle: &SandboxHandle,
        config: &RuntimeConfigV1,
    ) -> Result<(), RuntimeError> {
        if config.pool.fc_warm == 0 {
            return Ok(());
        }
        let Some(pool) = self.ensure_pool(handle, config)? else {
            return Ok(());
        };
        let fc = config
            .firecracker
            .as_ref()
            .ok_or_else(|| invalid("warm pool requires firecracker settings"))?;
        let shape = WarmPoolShape::from_firecracker(fc);
        pool.replenish(&shape, config.pool.fc_warm as usize)
            .map(|_| ())
            .map_err(RuntimeError::from)
    }

    fn replenish_pool_best_effort(&self, handle: &SandboxHandle, config: &RuntimeConfigV1) {
        if let Err(error) = self.replenish_pool(handle, config) {
            eprintln!(
                "agentvfs: warm pool replenish for {} generation {} failed: {error}",
                handle.sandbox_id.as_str(),
                handle.generation
            );
        }
    }

    fn close_pool(&self, handle: &SandboxHandle) {
        let removed = lock_unpoisoned(&self.pools).remove(&Self::key(handle));
        if let Some(pool) = removed {
            let root_dir = pool.config().root_dir.clone();
            let parent_dir = root_dir.parent().map(Path::to_path_buf);
            let pending_claims = pool.pending_claims();
            let _ = pool.close();
            if pending_claims == 0 {
                let _ = fs::remove_dir_all(&root_dir);
                if let Some(parent_dir) = parent_dir {
                    let _ = fs::remove_dir(parent_dir);
                }
            }
        }
    }

    /// Clean a persisted per-sandbox warm pool left behind by a crashed or
    /// restarted Runtime. An existing pool is opened so its initial recovery
    /// reaps recorded warm-slot orphans and stale slot artifacts, then closed
    /// without replenishing; the pool root and stale warm socket files are
    /// removed. A pool still leased by a live owner is left untouched.
    fn cleanup_persisted_pool(
        &self,
        handle: &SandboxHandle,
        config: &RuntimeConfigV1,
    ) -> Result<(), RuntimeError> {
        let Some(pool_config) = pool_config_for(handle, config)? else {
            return Ok(());
        };
        let root_dir = pool_config.root_dir.clone();
        let socket_dir = pool_config.socket_dir.clone();
        let pool_id = pool_config.pool_id.clone();
        if let Some(pool) = lock_unpoisoned(&self.pools).remove(&Self::key(handle)) {
            let _ = pool.close();
            let _ = fs::remove_dir_all(&root_dir);
        }
        if root_dir.exists() {
            match FcWarmPool::open(pool_config) {
                Ok(pool) => {
                    pool.close().map_err(RuntimeError::from)?;
                    match fs::remove_dir_all(&root_dir) {
                        Ok(()) => {}
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => {
                            return Err(state_io(&root_dir, "remove warm pool root", error))
                        }
                    }
                }
                Err(WarmPoolError::PoolOwned { .. }) => return Ok(()),
                Err(error) => return Err(error.into()),
            }
        }
        let _ = fs::remove_dir(socket_dir.join("pool"));
        cleanup_stale_warm_sockets(&socket_dir, &pool_id)?;
        Ok(())
    }

    fn close_all_pools(&self) {
        let pools: Vec<Arc<FcWarmPool>> = std::mem::take(&mut *lock_unpoisoned(&self.pools))
            .into_values()
            .collect();
        for pool in pools {
            let root_dir = pool.config().root_dir.clone();
            let parent_dir = root_dir.parent().map(Path::to_path_buf);
            let pending_claims = pool.pending_claims();
            let _ = pool.close();
            if pending_claims == 0 {
                let _ = fs::remove_dir_all(&root_dir);
                if let Some(parent_dir) = parent_dir {
                    let _ = fs::remove_dir(parent_dir);
                }
            }
        }
    }

    fn shutdown_internal(&self) {
        let runtimes: Vec<RuntimeCell> =
            lock_unpoisoned(&self.runtimes).values().cloned().collect();
        for cell in runtimes {
            lock_unpoisoned(&cell).join_seed_build();
        }
        lock_unpoisoned(&self.storage_contexts).clear();
        lock_unpoisoned(&self.cow_templates).clear();
        let families: Vec<Arc<FamilyRuntime>> =
            std::mem::take(&mut *lock_unpoisoned(&self.families))
                .into_values()
                .collect();
        for family in families {
            family.shutdown();
        }
        self.close_all_pools();
    }

    /// Spawn or claim a pre-boot Firecracker for restore/fork. The active
    /// sandbox process record is persisted immediately after spawn/claim and
    /// before any readiness/config work. A warm-pool claim keeps its pool
    /// record until that active record is durable, then completes the
    /// explicit handoff. Exhausted/wrong-shape pools fall back to a cold
    /// spawn. The returned supervisor owns the FC process and is transferred
    /// into the new SandboxRuntime.
    fn prepare_fc(
        &self,
        handle: &SandboxHandle,
        config: &RuntimeConfigV1,
        paths: &SandboxPaths,
        media: &SandboxMediaPaths,
    ) -> Result<PreparedFc, PrepareFcFailure> {
        let fc = config
            .firecracker
            .as_ref()
            .ok_or_else(|| invalid("live_deferred backend requires firecracker settings"))?;
        require_executable(&fc.binary, "firecracker binary")?;
        if config.pool.fc_warm != 0 {
            let pool = self
                .ensure_pool(handle, config)?
                .expect("fc_warm > 0 yields a pool config");
            let shape = WarmPoolShape::from_firecracker(fc);
            let claimed: Result<ClaimedFcSlot, WarmPoolError> = match pool.claim(&shape) {
                Ok(slot) => Ok(slot),
                Err(WarmPoolError::Exhausted { .. })
                | Err(WarmPoolError::WrongShape { .. })
                | Err(WarmPoolError::Closed) => pool.spawn_cold(&shape),
                Err(other) => Err(other),
            };
            match claimed {
                Ok(slot) => {
                    let mut slot = slot;
                    let pool_id = pool.config().pool_id.clone();
                    let slot_id = slot.slot_id();
                    let identity = slot.identity();
                    let keep_grace_ms = config.kill_escalation.kill_grace_ms;
                    let slot_dir = slot.slot_dir().to_path_buf();
                    let api_socket = slot.api_socket().to_path_buf();
                    let fifo_path = slot.fifo_path().to_path_buf();
                    let guest_log = slot.guest_log().to_path_buf();
                    let fc_log = slot.fc_log().to_path_buf();
                    let vhost_socket = slot_dir.join(NYDUSD_VHOST_SOCKET_NAME);
                    let fifo = match slot.take_fifo() {
                        Some(fifo) => fifo,
                        None => match open_fifo_nonblocking(&fifo_path) {
                            Ok(fifo) => fifo,
                            Err(error) => {
                                let cleanup_confirmed = slot.kill(keep_grace_ms).is_ok();
                                let _ = slot.cleanup_runtime_files();
                                remove_claimed_slot_dir(config, &slot_dir);
                                let _ = pool.complete_claim(slot_id, identity);
                                return Err(PrepareFcFailure {
                                    error,
                                    cleanup_unconfirmed: !cleanup_confirmed,
                                });
                            }
                        },
                    };
                    match observe_process(&identity) {
                        Ok(ProcessObservation::Running { .. }) => {}
                        observed => {
                            let cleanup_confirmed = slot.kill(keep_grace_ms).is_ok();
                            let _ = slot.cleanup_runtime_files();
                            remove_claimed_slot_dir(config, &slot_dir);
                            let _ = pool.complete_claim(slot_id, identity);
                            let error = match observed {
                                Ok(_) => RuntimeError::ChildExited {
                                    child: u64::from(identity.pid),
                                    status: 0,
                                },
                                Err(error) => RuntimeError::from(error),
                            };
                            return Err(PrepareFcFailure {
                                error,
                                cleanup_unconfirmed: !cleanup_confirmed,
                            });
                        }
                    }
                    let extra = fc_record_extra_json(
                        &fifo_path,
                        &guest_log,
                        &fc_log,
                        &vhost_socket,
                        &api_socket,
                        Some(&slot_dir),
                        Some(&pool_id),
                    );
                    let fc_handle = slot.process_handle();
                    if let Err(error) = merge_spawned_process_extra(
                        handle,
                        paths,
                        "firecracker",
                        fc_handle,
                        api_socket.clone(),
                        Some(extra),
                    ) {
                        let cleanup_confirmed = slot.kill(keep_grace_ms).is_ok();
                        let _ = slot.cleanup_runtime_files();
                        remove_claimed_slot_dir(config, &slot_dir);
                        let _ = pool.complete_claim(slot_id, identity);
                        return Err(PrepareFcFailure {
                            error,
                            cleanup_unconfirmed: !cleanup_confirmed,
                        });
                    }
                    if let Err(error) = slot.complete_handoff(&pool) {
                        let cleanup_confirmed = slot.kill(keep_grace_ms).is_ok();
                        let _ = slot.cleanup_runtime_files();
                        remove_claimed_slot_dir(config, &slot_dir);
                        return Err(PrepareFcFailure {
                            error: error.into(),
                            cleanup_unconfirmed: !cleanup_confirmed,
                        });
                    }
                    let parts = slot.into_parts();
                    return Ok(PreparedFc {
                        supervisor: parts.supervisor,
                        fc_handle: parts.handle,
                        fifo,
                        fifo_path,
                        guest_log,
                        fc_log,
                        fc_api_socket: api_socket,
                        vhost_socket,
                        claimed_slot_dir: Some(slot_dir),
                        pool_id: Some(pool_id),
                    });
                }
                Err(WarmPoolError::Exhausted { .. })
                | Err(WarmPoolError::WrongShape { .. })
                | Err(WarmPoolError::Closed) => {
                    // Cold fallback below.
                }
                Err(error) => {
                    return Err(PrepareFcFailure {
                        error: error.into(),
                        cleanup_unconfirmed: false,
                    })
                }
            }
        }
        fs::create_dir_all(&config.sandbox_dir)
            .map_err(|error| state_io(&config.sandbox_dir, "create sandbox_dir", error))?;
        fs::create_dir_all(&config.socket_dir)
            .map_err(|error| state_io(&config.socket_dir, "create socket_dir", error))?;
        ensure_fifo(&media.fifo)?;
        let fifo = open_fifo_nonblocking(&media.fifo)?;
        let mut supervisor = ProcessSupervisor::new();
        let spec = firecracker_process_spec(config, paths, &fifo, handle.sandbox_id.as_str())?;
        let fc_handle = supervisor.spawn(&spec).map_err(RuntimeError::from)?;
        let api_socket = paths.firecracker_api_socket.clone();
        let extra = fc_record_extra_json(
            &media.fifo,
            &media.guest_log,
            &media.firecracker_log,
            &paths.vhost_socket,
            &api_socket,
            None,
            None,
        );
        if let Err(error) = merge_spawned_process_extra(
            handle,
            paths,
            "firecracker",
            fc_handle,
            api_socket.clone(),
            Some(extra),
        ) {
            let cleanup_confirmed = supervisor
                .kill(fc_handle, config.kill_escalation.kill_grace_ms)
                .is_ok();
            let _ = remove_socket_file(&api_socket);
            return Err(PrepareFcFailure {
                error,
                cleanup_unconfirmed: !cleanup_confirmed,
            });
        }
        let ready_timeout = config.timeouts.ready_ms;
        let policy =
            ReadyPolicy::new(ready_timeout, "firecracker-restore-socket").with_poll_interval_ms(20);
        let probe = api_socket.clone();
        if let Err(error) =
            supervisor.wait_ready_with(fc_handle, &policy, |_| is_socket_file(&probe))
        {
            let cleanup_confirmed = supervisor
                .kill(fc_handle, config.kill_escalation.kill_grace_ms)
                .is_ok();
            let _ = remove_socket_file(&api_socket);
            return Err(PrepareFcFailure {
                error: RuntimeError::from(error),
                cleanup_unconfirmed: !cleanup_confirmed,
            });
        }
        Ok(PreparedFc {
            supervisor,
            fc_handle,
            fifo,
            fifo_path: media.fifo.clone(),
            guest_log: media.guest_log.clone(),
            fc_log: media.firecracker_log.clone(),
            fc_api_socket: paths.firecracker_api_socket.clone(),
            vhost_socket: paths.vhost_socket.clone(),
            claimed_slot_dir: None,
            pool_id: None,
        })
    }

    /// Stop/reap the old generation before a restore: discard the retained
    /// capture child, kill firecracker first, then nydusd WITHOUT its SIGTERM
    /// checkpoint side effect (SIGKILL), then memsnap serve; remove sockets
    /// and the FIFO; confirm the store writer.lock/lease is free.
    fn stop_generation_for_restore(
        &self,
        call: &BackendCall<'_>,
        config: &RuntimeConfigV1,
        paths: &SandboxPaths,
        media: &SandboxMediaPaths,
        preserve_pin_owners: &[&Path],
    ) -> Result<(), RuntimeError> {
        let kill_grace_ms = config.kill_escalation.kill_grace_ms;
        let key = Self::key(call.handle);
        if let Some(runtime_arc) = self.remove_runtime(call.handle) {
            let mut reinsert = false;
            let mut early_error: Option<RuntimeError> = None;
            {
                let mut runtime = lock_unpoisoned(&runtime_arc);
                let nydusd_identity = runtime.nydusd.map(|handle| handle.identity);
                let family = runtime.family.take();
                runtime.join_seed_build();
                if let Some(error) =
                    kill_live_runtime_processes(&mut runtime, config, kill_grace_ms)
                {
                    runtime.family = family;
                    reinsert = true;
                    early_error = Some(error);
                } else {
                    if let Some(identity) = nydusd_identity {
                        if runtime.nydusd.is_none() {
                            remove_child_nydusd_pin(config, identity.pid);
                        }
                    }
                    let pins = runtime.target_pins.take();
                    match self.release_family_after_direct_death(family.as_ref(), &key, pins) {
                        FamilyPinRelease::ShutdownFailed(error) => {
                            runtime.family = family;
                            reinsert = true;
                            early_error = Some(error);
                        }
                        FamilyPinRelease::NoFamily
                        | FamilyPinRelease::Shared
                        | FamilyPinRelease::FamilyStopped => {
                            runtime.family = None;
                        }
                    }
                    if !reinsert {
                        drop(runtime.storage_seed.take());
                        if let Err(error) = self.retire_unreferenced_families() {
                            early_error.get_or_insert(error);
                        }
                        if let Err(error) =
                            cleanup_runtime_effective_files(&runtime, config, paths, media)
                        {
                            early_error = Some(error);
                        }
                    }
                }
            }
            if reinsert {
                self.reinsert_runtime_cell(key, runtime_arc);
                return Err(early_error.expect("reinsert path retains cleanup error"));
            }
            if let Some(error) = early_error {
                return Err(error);
            }
            self.drop_retained_target_pins(call.handle);
            self.remove_recorded_target_pins_safe(config, preserve_pin_owners)?;
        } else {
            let persisted = read_persisted_processes(paths);
            cleanup_orphan_records(&persisted, None, kill_grace_ms)?;
            for record in &persisted {
                if record.role == "nydusd" {
                    if let Some(identity) = record.identity {
                        remove_child_nydusd_pin(config, identity.pid);
                    }
                }
            }
            cleanup_persisted_runtime_files(&persisted, config, paths, media)?;
            self.release_family_references_for_runtime(&key)?;
            self.retire_unreferenced_families()?;
            self.drop_retained_target_pins(call.handle);
            self.remove_recorded_target_pins_safe(config, preserve_pin_owners)?;
        }
        wait_writer_lock_free(
            &config.store,
            Duration::from_millis(config.timeouts.ready_ms.clamp(100, 5_000)),
        )
    }

    /// Restore a committed landed checkpoint: verify exact CAS target
    /// commit/manifest/compat + vmstate tail from layered stores, pin the
    /// target closure, stop/reap the old generation, bind memsnap serve
    /// front+backend sockets, claim or cold-spawn FC, start nydusd with the
    /// per-sandbox `AGENTVFS_MEMSERVE_SOCK`, load the snapshot with dual-UFFD
    /// before vring enable, pin the exact commit while paused, resume and
    /// release the drained guest.
    fn live_restore(
        &self,
        call: &BackendCall<'_>,
        target: &CheckpointRef,
    ) -> Result<BackendRestoreOutcome, RuntimeError> {
        let config = call.config;
        validate_backend_config(config)?;
        if !config.mem.is_live_deferred() {
            return Err(RuntimeError::NotImplemented {
                feature: "restore in fs_only v1 mode (live_deferred only)".into(),
            });
        }
        target.validate()?;
        let manifest = target
            .manifest
            .ok_or_else(|| invalid("restore target requires a landed memory manifest"))?;
        let paths = call.paths;
        let media = sandbox_media_paths(config);
        let parent_layers = config_parent_store_layers(config, call.parent_store_layers);
        let total_started = Instant::now();
        let mut timings = RecoveryTimings::default();

        if config.pool.fc_warm != 0 {
            let _ = pool_config_for(call.handle, config)?;
        }
        if !config.store.join("version").exists() {
            return Err(invalid(format!(
                "store {} is not initialized",
                config.store.display()
            )));
        }
        let commit = {
            let store = open_object_store_read_only_layered(&config.store, &parent_layers)?;
            let tag = store.object_tag(&target.commit).map_err(|error| {
                invalid(format!(
                    "restore target commit {}: {error}",
                    hash_to_hex(&target.commit)
                ))
            })?;
            if tag.as_slice() != COMMIT_TAG {
                return Err(invalid(format!(
                    "restore target {} is not a commit object",
                    hash_to_hex(&target.commit)
                )));
            }
            store.read_commit(&target.commit).map_err(|error| {
                invalid(format!(
                    "read restore target commit {}: {error}",
                    hash_to_hex(&target.commit)
                ))
            })?
        };
        if commit.runtime_snapshot_ref != Some(manifest) {
            return Err(invalid(format!(
                "restore target commit {} runtime_snapshot_ref does not equal manifest {}",
                hash_to_hex(&target.commit),
                hash_to_hex(&manifest)
            )));
        }
        let commit_compat = commit.runtime_compat.clone().ok_or_else(|| {
            invalid(format!(
                "restore target commit {} has no runtime compat",
                hash_to_hex(&target.commit)
            ))
        })?;
        let commit_hex = hash_to_hex(&target.commit);
        let tree_hex = hash_to_hex(&commit.tree);
        let manifest_hex = hash_to_hex(&manifest);
        let head = {
            let layers = open_memory_layers_read_only_cfg(&config.store, &parent_layers)?;
            let head = layered_manifest_head(&layers, &manifest)
                .map_err(|error| invalid(format!("restore manifest head: {error}")))?;
            if !head.is_fc() || head.block_count != 1 {
                return Err(invalid(
                    "restore target manifest is not the single-block FC shape",
                ));
            }
            if head.fs_root != commit.tree {
                return Err(invalid(format!(
                    "restore manifest fs_root {} != commit tree {tree_hex}",
                    hash_to_hex(&head.fs_root)
                )));
            }
            layered_verify_closure(&layers, &[manifest])
                .map_err(|error| invalid(format!("restore manifest closure: {error}")))?;
            head
        };
        let vmstate = canonical_vmstate_path(config, &manifest);
        verify_vmstate_tail(&vmstate, &head.tail_hash, MAX_VMSTATE_BYTES)?;
        let quiesce = read_quiesce_sidecar(config, &manifest)?;

        let restore_pins = LifetimeTargetPins::acquire(
            config,
            &parent_layers,
            "restore",
            target.commit,
            manifest,
        )?;

        let stop_started = Instant::now();
        self.stop_generation_for_restore(
            call,
            config,
            paths,
            &media,
            &[restore_pins.owner_path()],
        )?;
        timings.stop_us = elapsed_us(stop_started);

        let operation_timeout = config.timeouts.operation_ms;
        let ready_timeout = config.timeouts.ready_ms;
        let kill_grace_ms = config.kill_escalation.kill_grace_ms;
        let memsnap_binary = resolve_memsnap_binary(config)?;
        let (serve_front, serve_back) = serve_socket_paths(paths);
        validate_socket_path(&serve_front).map_err(RuntimeError::from)?;
        validate_socket_path(&serve_back).map_err(RuntimeError::from)?;

        let mut runtime = match self.prepare_fc(call.handle, config, paths, &media) {
            Ok(prepared) => {
                let mut runtime = SandboxRuntime::from_prepared(prepared);
                runtime.target_pins = Some(restore_pins);
                runtime
            }
            Err(failure) => {
                if failure.cleanup_unconfirmed {
                    self.retain_target_pins(call.handle, vec![restore_pins]);
                } else {
                    drop(restore_pins);
                }
                return Err(failure.error);
            }
        };
        if let Err(error) = write_nydusd_config_with_options(
            config,
            &media.nydusd_config,
            Some(&runtime.fc_api_socket),
            &parent_layers,
        ) {
            self.cleanup_uninstalled_live_runtime(
                call.handle,
                &mut runtime,
                config,
                paths,
                &media,
                kill_grace_ms,
            );
            return Err(error);
        }
        let effective_paths = runtime.effective_paths(paths);
        let fc_handle = runtime
            .firecracker
            .ok_or_else(|| invalid("prepared firecracker process missing"))?;
        let cow_template = if config.mem.is_cow() {
            Some(self.cow_template(config, &parent_layers, &manifest)?)
        } else {
            None
        };

        let restore_result = (|| -> Result<(RecoveryTimings, u32), RuntimeError> {
            let mut inner_timings = RecoveryTimings::default();
            // 1. memsnap serve: bind front + backend sockets BEFORE FC load.
            let serve_started = Instant::now();
            for path in [&serve_front, &serve_back] {
                match probe_unix_socket(path).map_err(RuntimeError::from)? {
                    SocketProbe::Absent => {}
                    SocketProbe::Stale => {
                        clear_stale_socket(path).map_err(RuntimeError::from)?;
                    }
                    SocketProbe::Live => {
                        return Err(invalid(format!(
                            "serve socket {} is live; refusing restore",
                            path.display()
                        )))
                    }
                    SocketProbe::NotSocket { reason } => {
                        return Err(invalid(format!(
                            "serve socket path {} is not a Unix socket: {reason}",
                            path.display()
                        )))
                    }
                }
            }
            let serve_spec = if let Some(template) = &cow_template {
                memsnap_cow_serve_spec_with_sockets(
                    config,
                    &manifest,
                    &memsnap_binary,
                    &serve_front,
                    &serve_back,
                    &parent_layers,
                    &serve_log_path(config),
                    template,
                    &runtime.fc_api_socket,
                )?
            } else {
                memsnap_serve_process_spec(
                config,
                paths,
                &manifest,
                &memsnap_binary,
                &parent_layers,
                )?
            };
            let serve_handle = runtime
                .supervisor
                .spawn(&serve_spec)
                .map_err(RuntimeError::from)?;
            runtime.serve = Some(serve_handle);
            merge_spawned_process(
                call.handle,
                paths,
                "serve",
                serve_handle,
                serve_front.clone(),
            )?;
            let policy =
                ReadyPolicy::new(ready_timeout, "memsnap-serve-ready").with_poll_interval_ms(20);
            let front_probe = serve_front.clone();
            let back_probe = serve_back.clone();
            runtime
                .supervisor
                .wait_ready_with(serve_handle, &policy, |_| {
                    is_socket_file(&front_probe) && is_socket_file(&back_probe)
                })
                .map_err(|error| {
                    invalid(format!(
                        "memsnap serve not ready: {error}; log: {}",
                        read_log_tail(&serve_log_path(config), 4096)
                    ))
                })?;
            runtime.serve_sockets = Some((serve_front.clone(), serve_back.clone()));
            if let Some(template) = &cow_template {
                let export = CowChildExport::open(serve_handle.identity.pid, template.mem_size())
                    .map_err(|error| {
                    invalid(format!("open COW coordinator export: {error}"))
                })?;
                export
                    .set_fc_api(&runtime.fc_api_socket)
                    .map_err(|error| invalid(format!("bind COW FC API: {error}")))?;
                runtime.cow = Some(export);
            }
            inner_timings.serve_us = elapsed_us(serve_started);

            // 2. nydusd with the per-sandbox AGENTVFS_MEMSERVE_SOCK env.
            let fs_started = Instant::now();
            let nydusd_spec =
                nydusd_restore_process_spec(config, &effective_paths, &serve_back, target.commit)?;
            let nydusd_handle = runtime
                .supervisor
                .spawn(&nydusd_spec)
                .map_err(RuntimeError::from)?;
            runtime.nydusd = Some(nydusd_handle);
            merge_spawned_process(
                call.handle,
                paths,
                "nydusd",
                nydusd_handle,
                runtime.vhost_socket.clone(),
            )?;
            let vhost_probe = runtime.vhost_socket.clone();
            let api_probe = effective_paths.nydusd_api_socket.clone();
            let branch_probe = config.branch.clone();
            let probe_timeout = ready_timeout.clamp(50, 500);
            let ny_policy =
                ReadyPolicy::new(ready_timeout, "nydusd-restore-ready").with_poll_interval_ms(20);
            runtime
                .supervisor
                .wait_ready_with(nydusd_handle, &ny_policy, |_| {
                    if !is_socket_file(&vhost_probe) || !is_socket_file(&api_probe) {
                        return false;
                    }
                    match unix_http_checked_json(
                        &api_probe,
                        "GET",
                        "/api/v2/agentvfs/status",
                        None,
                        probe_timeout,
                    ) {
                        Ok(value) => {
                            value.get("branch").and_then(Value::as_str)
                                == Some(branch_probe.as_str())
                        }
                        Err(_) => false,
                    }
                })
                .map_err(|error| {
                    let detail = format!(
                        "{}\n{}",
                        read_log_tail(&media.nydusd_stderr_log, 4096),
                        read_log_tail(&media.nydusd_log, 4096)
                    );
                    if detail.contains("already has a live writer") {
                        RuntimeError::WriterLeaseHeld {
                            detail: format!(
                                "nydusd refused store writer.lock during restore: {detail}"
                            ),
                        }
                    } else {
                        invalid(format!("nydusd restore not ready: {error}; {detail}"))
                    }
                })?;
            // 3. Pin the exact target commit+manifest on the new daemon.
            let rollback_body = json!({
                "root": commit_hex,
                "include_delta": false,
                "include_rb_pack": false,
            })
            .to_string();
            let pin_value = unix_http_checked_json(
                &effective_paths.nydusd_api_socket,
                "POST",
                "/api/v2/agentvfs/rollback",
                Some(&rollback_body),
                operation_timeout,
            )
            .map_err(|error| http_error_to_runtime(error, "restore-rollback-pin"))?;
            let resp_head = pin_value
                .get("head")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("restore rollback response missing head"))?;
            let resp_branch = pin_value
                .get("branch")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("restore rollback response missing branch"))?;
            if resp_head != commit_hex || resp_branch != config.branch {
                return Err(invalid(format!(
                    "restore rollback response mismatch: branch={resp_branch:?} head={resp_head:?}, expected branch={:?} head={commit_hex}",
                    config.branch
                )));
            }
            let pinned = fetch_nydusd_status(
                &effective_paths.nydusd_api_socket,
                operation_timeout,
                "restore-pin-status",
            )?;
            if pinned.branch != config.branch
                || pinned.commit.as_deref() != Some(commit_hex.as_str())
                || pinned.head.as_deref() != Some(tree_hex.as_str())
                || pinned.runtime_snapshot_ref.as_deref() != Some(manifest_hex.as_str())
                || pinned.runtime_compat.as_ref() != Some(&commit_compat)
            {
                return Err(invalid(format!(
                    "nydusd status after restore pin mismatch: branch={:?} commit={:?} head={:?} snapshot={:?}",
                    pinned.branch, pinned.commit, pinned.head, pinned.runtime_snapshot_ref
                )));
            }
            inner_timings.fs_us = elapsed_us(fs_started);

            // 4. Snapshot load with UFFD backend (FC was already prepared).
            let load_started = Instant::now();
            let load_body = json!({
                "snapshot_path": path_string(&vmstate),
                "mem_backend": {
                    "backend_path": cow_template
                        .as_ref()
                        .map(|template| path_string(&template.lower_path()))
                        .unwrap_or_else(|| path_string(&serve_front)),
                    "backend_type": if cow_template.is_some() { "Cow" } else { "Uffd" },
                },
                "resume_vm": false,
                "track_dirty_pages": true,
            });
            let load_result = fc_call_empty(
                &runtime.fc_api_socket,
                "PUT",
                "/snapshot/load",
                Some(&load_body),
                operation_timeout,
                "firecracker-snapshot-load",
            );
            if let Err(error) = load_result {
                let nydusd_dead = match runtime.nydusd {
                    Some(handle) => runtime
                        .supervisor
                        .reap(handle)
                        .map_err(RuntimeError::from)?
                        .is_some(),
                    None => true,
                };
                let serve_dead = match runtime.serve {
                    Some(handle) => runtime
                        .supervisor
                        .reap(handle)
                        .map_err(RuntimeError::from)?
                        .is_some(),
                    None => true,
                };
                let fc_dead = runtime
                    .supervisor
                    .reap(fc_handle)
                    .map_err(RuntimeError::from)?
                    .is_some();
                let mut detail = format!("snapshot load failed: {error}");
                if nydusd_dead {
                    detail.push_str(&format!(
                        "; nydusd exited (cooperative UFFD registration failure): {} {}",
                        read_log_tail(&media.nydusd_stderr_log, 2048),
                        read_log_tail(&media.nydusd_log, 2048)
                    ));
                }
                if serve_dead {
                    detail.push_str(&format!(
                        "; memsnap serve exited: {}",
                        read_log_tail(&serve_log_path(config), 2048)
                    ));
                }
                if fc_dead {
                    detail.push_str(&format!(
                        "; firecracker exited: {}",
                        read_log_tail(&runtime.fc_log, 2048)
                    ));
                }
                return Err(if nydusd_dead || serve_dead {
                    RuntimeError::UffdRegistrationFailed { detail }
                } else {
                    error
                });
            }
            if let Some(exit) = runtime
                .supervisor
                .reap(fc_handle)
                .map_err(RuntimeError::from)?
            {
                return Err(RuntimeError::ChildExited {
                    child: u64::from(fc_handle.identity.pid),
                    status: exit.status_code(),
                });
            }
            if let Some(handle) = runtime.nydusd {
                if let Some(exit) = runtime
                    .supervisor
                    .reap(handle)
                    .map_err(RuntimeError::from)?
                {
                    return Err(RuntimeError::UffdRegistrationFailed {
                        detail: format!(
                            "nydusd exited after snapshot load (status {}): {} {}",
                            exit.status_code(),
                            read_log_tail(&media.nydusd_stderr_log, 2048),
                            read_log_tail(&media.nydusd_log, 2048)
                        ),
                    });
                }
            }
            if let Some(handle) = runtime.serve {
                if let Some(exit) = runtime
                    .supervisor
                    .reap(handle)
                    .map_err(RuntimeError::from)?
                {
                    return Err(RuntimeError::UffdRegistrationFailed {
                        detail: format!(
                            "memsnap serve exited after snapshot load (status {}): {}",
                            exit.status_code(),
                            read_log_tail(&serve_log_path(config), 2048)
                        ),
                    });
                }
            }
            inner_timings.load_us = elapsed_us(load_started);

            // 5. Verify the exact target restored by the commit override.
            let after_load = fetch_nydusd_status(
                &effective_paths.nydusd_api_socket,
                operation_timeout,
                "restore-status-after-load",
            )?;
            if after_load.branch != config.branch
                || after_load.commit.as_deref() != Some(commit_hex.as_str())
                || after_load.head.as_deref() != Some(tree_hex.as_str())
                || after_load.runtime_snapshot_ref.as_deref() != Some(manifest_hex.as_str())
                || after_load.runtime_compat.as_ref() != Some(&commit_compat)
            {
                return Err(RuntimeError::UffdRegistrationFailed {
                    detail: format!(
                        "nydusd status after restore re-pin mismatch: branch={:?} commit={:?} head={:?} snapshot={:?}",
                        after_load.branch,
                        after_load.commit,
                        after_load.head,
                        after_load.runtime_snapshot_ref
                    ),
                });
            }
            runtime.guest_reader.reset_path(runtime.guest_log.clone());
            runtime.guest_reader.skip_to_end();
            let resume_started = Instant::now();
            fc_call_empty(
                &runtime.fc_api_socket,
                "PATCH",
                "/vm",
                Some(&json!({"state": "Resumed"})),
                operation_timeout,
                "firecracker-restore-resume",
            )?;
            if let Some(cow) = &runtime.cow {
                cow.mark_resumed()
                    .map_err(|error| invalid(format!("mark COW resumed: {error}")))?;
            }
            if let Some(exit) = runtime
                .supervisor
                .reap(fc_handle)
                .map_err(RuntimeError::from)?
            {
                return Err(RuntimeError::ChildExited {
                    child: u64::from(fc_handle.identity.pid),
                    status: exit.status_code(),
                });
            }
            if let Some(GuestQuiesce::Drain { seq }) = quiesce {
                let lineage = format!("restore{}", call.handle.generation);
                runtime.release_guest_go(
                    seq,
                    &format!("GO {seq} - lin:{lineage}"),
                    config.timeouts.quiesce_ms,
                )?;
            }
            inner_timings.resume_us = elapsed_us(resume_started);
            runtime.started = true;
            runtime.vm_paused = false;
            runtime.capture_seq = 0;
            runtime.memory_base = Some(CheckpointMemoryBase {
                manifest,
                depth: head.depth,
            });
            Ok((inner_timings, head.depth))
        })();

        match restore_result {
            Ok((inner_timings, depth)) => {
                timings.serve_us = inner_timings.serve_us;
                timings.fs_us = inner_timings.fs_us;
                timings.load_us = inner_timings.load_us;
                timings.resume_us = inner_timings.resume_us;
                let (processes_running, processes) = runtime.process_records(paths)?;
                if !processes_running {
                    self.cleanup_uninstalled_live_runtime(
                        call.handle,
                        &mut runtime,
                        config,
                        paths,
                        &media,
                        kill_grace_ms,
                    );
                    return Err(invalid(
                        "restore processes are not all running after snapshot load",
                    ));
                }
                let shape = match head.version {
                    crate::memsnap::MANIFEST_VERSION_FC if commit.parents.is_empty() => {
                        PendingManifestShape::RootDense
                    }
                    crate::memsnap::MANIFEST_VERSION_FC => PendingManifestShape::DiffDenseFlatten,
                    crate::memsnap::MANIFEST_VERSION_FC_SPARSE => {
                        PendingManifestShape::DiffSparse {
                            parent: head.parent.expect("sparse restore parent"),
                        }
                    }
                    _ => unreachable!("validated FC manifest version"),
                };
                let record = PendingCheckpointRecord {
                    operation_id: call.op_id.clone(),
                    is_root: head.depth == 0,
                    tree: commit.tree,
                    expected_old: commit.parents.first().copied(),
                    manifest,
                    manifest_depth: head.depth,
                    shape,
                    mem_size: head.page_count * crate::memsnap::PAGE_SIZE,
                    tail_hash: head.tail_hash,
                    vmstate: vmstate.clone(),
                    store: config.store.clone(),
                    dirty_parent: head.parent,
                    dirty_fetch: FetchState::NotIssued,
                    state: PendingState::Landed,
                    vm_paused: false,
                    resumed_at_ns: None,
                    blocked_subsequent_boundaries: false,
                    capture_retained: false,
                    quiesce: quiesce.map(guest_quiesce_to_pending),
                    vm_resumed: true,
                    guest_released: true,
                    detail: None,
                };
                timings.fork_seed_us = refresh_storage_seed(
                    self,
                    &mut runtime,
                    config,
                    &parent_layers,
                    call.handle,
                    call.op_id,
                    &call.paths.state_dir,
                    target.commit,
                    &record,
                    &commit_compat,
                );
                let generation = call.handle.generation;
                let resume_token =
                    ResumeToken::new(format!("resume-{}-restore", call.op_id.as_str()))
                        .map_err(|error| invalid(error.to_string()))?;
                self.insert_runtime(call.handle, runtime);
                timings.total_us = elapsed_us(total_started).max(1);
                self.replenish_pool_best_effort(call.handle, config);
                Ok(BackendRestoreOutcome {
                    generation,
                    resume_token,
                    timings,
                    manifest_depth: depth,
                    processes,
                })
            }
            Err(error) => {
                runtime.retained_capture.take();
                self.cleanup_uninstalled_live_runtime(
                    call.handle,
                    &mut runtime,
                    config,
                    paths,
                    &media,
                    kill_grace_ms,
                );
                Err(error)
            }
        }
    }

    /// Stop/kill a live-deferred single sandbox: discard any retained capture
    /// child, kill firecracker then nydusd (SIGKILL: no SIGTERM checkpoint
    /// side effect) and memsnap serve, clean sockets/FIFO and confirm the
    /// store writer.lock is free.
    fn stop_or_kill_live(
        &self,
        call: &BackendCall<'_>,
        config: &RuntimeConfigV1,
        paths: &SandboxPaths,
        media: &SandboxMediaPaths,
    ) -> Result<BackendStopOutcome, RuntimeError> {
        let _cow_recovery = lock_unpoisoned(&self.cow_recovery);
        let kill_grace_ms = config.kill_escalation.kill_grace_ms;
        let key = Self::key(call.handle);
        let mut records: Vec<ProcessRecord> = Vec::new();
        let mut cleanup_error: Option<RuntimeError> = None;
        if let Some(runtime_arc) = self.remove_runtime(call.handle) {
            let mut reinsert = false;
            let mut early_error: Option<RuntimeError> = None;
            {
                let mut runtime = lock_unpoisoned(&runtime_arc);
                let firecracker_identity = runtime.firecracker.map(|handle| handle.identity);
                let nydusd_identity = runtime.nydusd.map(|handle| handle.identity);
                let mut serve_identity = runtime.serve.map(|handle| handle.identity);
                let serve_socket = runtime
                    .serve_sockets
                    .as_ref()
                    .map(|(front, _)| front.clone())
                    .or_else(|| runtime.family_serve_socket.clone())
                    .unwrap_or_else(|| serve_socket_paths(paths).0);
                let family = runtime.family.take();
                let vhost_socket = runtime.vhost_socket.clone();
                let fc_api_socket = runtime.fc_api_socket.clone();
                let fc_extra = runtime.fc_record_extra();
                runtime.join_seed_build();
                let direct_error = kill_live_runtime_processes(&mut runtime, config, kill_grace_ms);
                if let Some(error) = direct_error {
                    // Direct processes are not confirmed dead: keep the
                    // child's family reference and every family-held pin
                    // untouched, and reinsert the linked runtime so a retry
                    // can confirm death before release_family_after_direct_death
                    // ever runs.
                    runtime.family = family;
                    reinsert = true;
                    early_error = Some(error);
                } else {
                    if let Some(identity) = nydusd_identity {
                        if runtime.nydusd.is_none() {
                            remove_child_nydusd_pin(config, identity.pid);
                        }
                    }
                    let pins = runtime.target_pins.take();
                    match self.release_family_after_direct_death(family.as_ref(), &key, pins) {
                        FamilyPinRelease::ShutdownFailed(error) => {
                            runtime.family = family;
                            reinsert = true;
                            early_error = Some(error);
                        }
                        FamilyPinRelease::Shared => {
                            runtime.family = None;
                        }
                        FamilyPinRelease::FamilyStopped => {
                            runtime.family = None;
                            if serve_identity.is_none() {
                                if let Some(family_ref) = family.as_ref() {
                                    serve_identity = Some(family_ref.process_identity());
                                }
                            }
                        }
                        FamilyPinRelease::NoFamily => {
                            runtime.family = None;
                        }
                    }
                }
                if !reinsert {
                    drop(runtime.storage_seed.take());
                    if let Some(identity) = serve_identity {
                        records.push(
                            ProcessRecord::new("serve", "serve", ProcessStateStatus::Stopped)
                                .with_identity(identity)
                                .with_socket(serve_socket),
                        );
                    }
                    if let Some(identity) = nydusd_identity {
                        records.push(
                            ProcessRecord::new("nydusd", "nydusd", ProcessStateStatus::Stopped)
                                .with_identity(identity)
                                .with_socket(vhost_socket),
                        );
                    }
                    if let Some(identity) = firecracker_identity {
                        records.push(
                            ProcessRecord::new(
                                "firecracker",
                                "firecracker",
                                ProcessStateStatus::Stopped,
                            )
                                .with_identity(identity)
                                .with_socket(fc_api_socket)
                                .with_extra(fc_extra),
                        );
                    }
                    if let Err(error) =
                        cleanup_runtime_effective_files(&runtime, config, paths, media)
                    {
                        cleanup_error.get_or_insert(error);
                    }
                }
            }
            if reinsert {
                self.reinsert_runtime_cell(key, runtime_arc);
                return Err(early_error.expect("reinsert path retains cleanup error"));
            }
            if let Err(error) = self.retire_unreferenced_families() {
                cleanup_error.get_or_insert(error);
            }
            self.drop_retained_target_pins(call.handle);
            if let Err(error) = self.remove_recorded_target_pins_safe(config, &[]) {
                cleanup_error.get_or_insert(error);
            }
        } else {
            let persisted = read_persisted_processes(paths);
            if let Err(error) =
                self.cleanup_orphans_preserving_registered_families(&persisted, kill_grace_ms)
            {
                cleanup_error.get_or_insert(error);
            } else {
                for record in &persisted {
                    if record.role == "nydusd" {
                        if let Some(identity) = record.identity {
                            remove_child_nydusd_pin(config, identity.pid);
                        }
                    }
                }
                match self
                    .release_family_references_for_runtime(&key)
                    .and_then(|()| self.retire_unreferenced_families())
                {
                    Ok(()) => {
                        self.drop_retained_target_pins(call.handle);
                        if let Err(error) = self.remove_recorded_target_pins_safe(config, &[]) {
                            cleanup_error.get_or_insert(error);
                        }
                    }
                    Err(error) => {
                        cleanup_error.get_or_insert(error);
                    }
                }
            }
            if let Err(error) = cleanup_persisted_runtime_files(&persisted, config, paths, media) {
                cleanup_error.get_or_insert(error);
            }
            records = persisted.iter().map(stopped_from_record).collect();
        }
        self.close_pool(call.handle);
        if let Err(error) = wait_writer_lock_free(
            &config.store,
            Duration::from_millis(kill_grace_ms.clamp(100, 5_000)),
        ) {
            cleanup_error.get_or_insert(error);
        }
        if let Err(error) = self.cleanup_persisted_pool(call.handle, config) {
            cleanup_error.get_or_insert(error);
        }
        if let Some(error) = cleanup_error {
            return Err(error);
        }
        Ok(BackendStopOutcome { processes: records })
    }

    fn spawn_restore_nydusd(
        &self,
        sandbox: &SandboxHandle,
        config: &RuntimeConfigV1,
        paths: &SandboxPaths,
        runtime: &mut SandboxRuntime,
        serve_backend: &Path,
        commit: Hash,
    ) -> Result<(u64, u64), RuntimeError> {
        let media = sandbox_media_paths(config);
        let effective_paths = runtime.effective_paths(paths);
        let spec = nydusd_restore_process_spec(config, &effective_paths, serve_backend, commit)?;
        let spawn_started = Instant::now();
        let handle = runtime
            .supervisor
            .spawn(&spec)
            .map_err(RuntimeError::from)?;
        runtime.nydusd = Some(handle);
        let spawn_us = elapsed_us(spawn_started);
        let ready_started = Instant::now();
        merge_spawned_process(
            sandbox,
            paths,
            "nydusd",
            handle,
            runtime.vhost_socket.clone(),
        )?;
        let ready_timeout = config.timeouts.ready_ms;
        let probe_timeout = ready_timeout.clamp(50, 500);
        let policy = ReadyPolicy::new(ready_timeout, "nydusd-fork-ready").with_poll_interval_ms(20);
        let vhost = runtime.vhost_socket.clone();
        let api = effective_paths.nydusd_api_socket.clone();
        let branch = config.branch.clone();
        runtime
            .supervisor
            .wait_ready_with(handle, &policy, |_| {
                if !is_socket_file(&vhost) || !is_socket_file(&api) {
                    return false;
                }
                match unix_http_checked_json(
                    &api,
                    "GET",
                    "/api/v2/agentvfs/status",
                    None,
                    probe_timeout,
                ) {
                    Ok(value) => {
                        value.get("branch").and_then(Value::as_str) == Some(branch.as_str())
                    }
                    Err(_) => false,
                }
            })
            .map_err(|error| {
                let detail = format!(
                    "{}\n{}",
                    read_log_tail(&media.nydusd_stderr_log, 4096),
                    read_log_tail(&media.nydusd_log, 4096)
                );
                if detail.contains("already has a live writer") {
                    RuntimeError::WriterLeaseHeld {
                        detail: format!(
                            "child nydusd refused store writer.lock during fork: {detail}"
                        ),
                    }
                } else {
                    invalid(format!("child nydusd fork-ready failed: {error}; {detail}"))
                }
            })?;
        Ok((spawn_us, elapsed_us(ready_started)))
    }

    /// Consume a pre-created child runtime. Execution intents transfer the
    /// prepared runtime; legacy children first stop their nydusd and confirm
    /// the store writer lock is free.
    fn stop_precreated_child(
        &self,
        child: &ForkChildCall,
        kill_grace_ms: u64,
    ) -> (Result<PrecreatedChild, RuntimeError>, bool) {
        let Some(cell) = self.remove_runtime(&child.handle) else {
            return (
                Err(invalid(format!(
                    "fork child {} generation {} has no prepared nydusd runtime",
                    child.handle.sandbox_id.as_str(),
                    child.handle.generation
                ))),
                true,
            );
        };
        let mut runtime = lock_unpoisoned(&cell);
        if runtime.started || (runtime.execution_intent.is_none() && runtime.firecracker.is_some())
        {
            return (
                Err(invalid(format!(
                    "fork child {} runtime is started; fork requires a nydusd-only Preparing child",
                    child.handle.sandbox_id.as_str()
                ))),
                false,
            );
        }
        if let Some(target) = &runtime.execution_intent {
            if Some(target) != child.config.execution_seed.as_ref()
                || !runtime
                    .target_pins
                    .as_ref()
                    .is_some_and(LifetimeTargetPins::is_intact)
            {
                return (
                    Err(invalid(format!(
                        "fork child {} execution intent or exact-target pin is invalid",
                        child.handle.sandbox_id.as_str()
                    ))),
                    true,
                );
            }
            drop(runtime);
            let runtime = match Arc::try_unwrap(cell) {
                Ok(cell) => cell,
                Err(cell) => {
                    self.reinsert_runtime_cell(Self::key(&child.handle), cell);
                    return (
                        Err(invalid("execution intent runtime is still shared")),
                        false,
                    );
                }
            }
            .into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
            return (Ok(PrecreatedChild::Execution(Box::new(runtime))), true);
        }
        let mut error: Option<RuntimeError> = None;
        let mut nydusd_dead = true;
        if let Some(handle) = runtime.nydusd.take() {
            let identity = handle.identity;
            if let Err(kill_error) =
                kill_supervised_process(&mut runtime.supervisor, handle, kill_grace_ms)
            {
                runtime.nydusd = Some(handle);
                nydusd_dead = false;
                error.get_or_insert(RuntimeError::from(kill_error));
            } else {
                remove_child_nydusd_pin(&child.config, identity.pid);
            }
        }
        let media = sandbox_media_paths(&child.config);
        for path in [
            &child.paths.vhost_socket,
            &child.paths.nydusd_api_socket,
            &child.paths.firecracker_api_socket,
        ] {
            if let Err(remove_error) = remove_socket_file(path) {
                error.get_or_insert(remove_error);
            }
        }
        if let Err(remove_error) = remove_fifo_file(&media.fifo) {
            error.get_or_insert(remove_error);
        }
        if let Err(wait_error) = wait_writer_lock_free(
            &child.config.store,
            Duration::from_millis(kill_grace_ms.clamp(100, 5_000)),
        ) {
            error.get_or_insert(wait_error);
        }
        match error {
            Some(error) => (Err(error), nydusd_dead),
            None => (Ok(PrecreatedChild::Legacy(None)), nydusd_dead),
        }
    }

    fn discard_prewarmed_family(
        &self,
        parent: &SandboxHandle,
        state_dir: &Path,
        serve: MemsnapFamilyServe,
        canonical_pairs: &[ChildSocketPair],
    ) {
        let identity = serve.process_identity();
        let family = Arc::new(FamilyRuntime::new(serve, BTreeMap::new()));
        if let Some(cell) = self.runtime(parent) {
            let mut runtime = lock_unpoisoned(&cell);
            if let Some(seed) = runtime.storage_seed.as_mut() {
                if let Some(pins) = seed.pins.take() {
                    family.hold_pins(vec![pins]);
                }
            }
        }
        match family.release_unreferenced() {
            Ok(_) => {
                if let Err(error) =
                    remove_process_record(state_dir, SEED_SERVE_PROCESS_KEY, identity)
                {
                    eprintln!("agentvfs: failed to remove discarded seed serve record: {error}");
                }
            }
            Err(error) => {
                eprintln!(
                    "agentvfs: discarded prewarmed family shutdown is unconfirmed; retaining its record and pins: {error}"
                );
            }
        }
        for pair in canonical_pairs {
            let _ = remove_socket_file(&pair.front);
            let _ = remove_socket_file(&pair.backend);
        }
    }

    fn execution_template_for_child(
        &self,
        config: &RuntimeConfigV1,
        parent_layers: &[PathBuf],
        target: &CheckpointRef,
    ) -> Option<ExecutionParentTemplate> {
        let direct = config.parent_store.as_ref()?;
        if parent_layers.is_empty() {
            return None;
        }
        let candidates: Vec<RuntimeCell> =
            lock_unpoisoned(&self.runtimes).values().cloned().collect();
        for cell in candidates {
            let mut runtime = lock_unpoisoned(&cell);
            let pending_matches = runtime.seed_build.as_ref().is_some_and(|build| {
                build.checkpoint == *target
                    && build.store == *direct
                    && build.parent_layers == parent_layers[1..]
            });
            if pending_matches {
                runtime.join_seed_build();
            }
            let Some(seed) = runtime.storage_seed.as_mut() else {
                continue;
            };
            let checkpoint = seed.template.checkpoint().clone();
            if seed.store != *direct
                || seed.parent_layers != parent_layers[1..]
                || checkpoint.checkpoint().commit != target.commit
                || checkpoint.checkpoint().manifest != target.manifest
                || checkpoint.checkpoint().generation != target.generation
                || !seed
                    .pins
                    .as_ref()
                    .is_some_and(LifetimeTargetPins::is_intact)
            {
                continue;
            }
            let family = if config.fork_serve == ForkServeMode::Family {
                seed.claim_execution_family(config, parent_layers, target)
            } else {
                None
            };
            return Some(ExecutionParentTemplate {
                owner: seed.owner.clone(),
                state_dir: seed.state_dir.clone(),
                vmstate: seed.vmstate.clone(),
                quiesce: seed.quiesce.clone(),
                checkpoint: checkpoint.clone(),
                family,
                seed_pairs: seed.prewarm_pairs.clone(),
            });
        }
        None
    }

    fn release_execution_family_record(
        &self,
        child: &ForkChildCall,
        family: &Arc<FamilyRuntime>,
    ) -> Result<(), RuntimeError> {
        match family.release_child(&Self::key(&child.handle)) {
            Ok(last) => {
                remove_process_record(&child.paths.state_dir, "serve", family.process_identity())?;
                if last {
                    self.unregister_family(family);
                }
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    fn attach_execution_family(
        &self,
        parent: &SandboxHandle,
        parent_state_dir: &Path,
        checkpoint: &CheckpointRef,
        child: &ForkChildCall,
        family: Arc<FamilyRuntime>,
        seed_pairs: &[ChildSocketPair],
    ) -> Result<ChildSocketPair, RuntimeError> {
        let canonical = ChildSocketPair::for_socket_dir(&child.config.socket_dir)?;
        let result = (|| {
            let index = family.reserve_pair(Self::key(&child.handle))?;
            let seed_pair = seed_pairs
                .get(index)
                .ok_or_else(|| invalid("execution family pair index is out of bounds"))?;
            Self::link_prewarmed_family_sockets(
                std::slice::from_ref(seed_pair),
                std::slice::from_ref(child),
                std::slice::from_ref(&canonical),
            )?;
            persist_family_serve_for_children_at(
                std::slice::from_ref(child),
                std::slice::from_ref(&canonical),
                std::slice::from_ref(&index),
                seed_pairs.len(),
                family.identity().manifest,
                family.serve_handle(),
                &family.identity().serve_id,
                family.log_path(),
            )?;
            family.add_ref(Self::key(&child.handle), canonical.front.clone())?;
            self.register_family(&family);
            persist_seed_serve(
                parent,
                parent_state_dir,
                family.serve_handle(),
                seed_pairs[0].front.clone(),
                &family.identity().serve_id,
                family.log_path(),
                ProcessStateStatus::Running,
                checkpoint,
                seed_pairs.len(),
                true,
            )?;
            Ok(canonical.clone())
        })();
        if let Err(error) = result {
            let _ = remove_socket_file(&canonical.front);
            let _ = remove_socket_file(&canonical.backend);
            self.release_execution_family_record(child, &family)?;
            self.retire_unreferenced_families()?;
            return Err(error);
        }
        Ok(canonical)
    }

    fn link_prewarmed_family_sockets(
        seed_pairs: &[ChildSocketPair],
        children: &[ForkChildCall],
        canonical_pairs: &[ChildSocketPair],
    ) -> Result<(), RuntimeError> {
        let mut linked = Vec::new();
        let result = (|| {
            for ((seed, child), canonical) in seed_pairs
                .iter()
                .zip(children.iter())
                .zip(canonical_pairs.iter())
            {
                for (source, destination) in [
                    (&seed.front, &canonical.front),
                    (&seed.backend, &canonical.backend),
                ] {
                    if fs::symlink_metadata(destination).is_ok() {
                        return Err(invalid(format!(
                            "prewarmed family destination {} already exists for child {}",
                            destination.display(),
                            child.handle.sandbox_id.as_str()
                        )));
                    }
                    fs::hard_link(source, destination).map_err(|error| {
                        state_io(destination, "link prewarmed family socket", error)
                    })?;
                    linked.push(destination);
                }
            }
            Ok(())
        })();
        if result.is_err() {
            for destination in linked {
                let _ = fs::remove_file(destination);
            }
        }
        result
    }

    fn link_immutable_file(source: &Path, destination: &Path) -> Result<(), RuntimeError> {
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| state_io(parent, "create linked vmstate parent", error))?;
        }
        if fs::symlink_metadata(destination).is_ok() {
            let source_bytes =
                fs::read(source).map_err(|error| state_io(source, "read immutable file", error))?;
            let destination_bytes = fs::read(destination)
                .map_err(|error| state_io(destination, "read linked immutable file", error))?;
            if source_bytes == destination_bytes {
                return Ok(());
            }
            fs::remove_file(destination)
                .map_err(|error| state_io(destination, "replace stale immutable file", error))?;
        }
        match fs::hard_link(source, destination) {
            Ok(()) => Ok(()),
            Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {
                let tmp = destination.with_extension(format!("tmp.{}", std::process::id()));
                let copied = (|| -> io::Result<()> {
                    fs::copy(source, &tmp)?;
                    File::open(&tmp)?.sync_all()?;
                    fs::rename(&tmp, destination)?;
                    if let Some(parent) = destination.parent() {
                        File::open(parent)?.sync_all()?;
                    }
                    Ok(())
                })();
                if let Err(error) = copied {
                    let _ = fs::remove_file(&tmp);
                    return Err(state_io(destination, "copy immutable vmstate", error));
                }
                Ok(())
            }
            Err(error) => Err(state_io(destination, "hardlink immutable vmstate", error)),
        }
    }

    fn link_fork_guest_media(
        runtime: &SandboxRuntime,
        media: &SandboxMediaPaths,
    ) -> Result<(), RuntimeError> {
        let mut linked = Vec::new();
        for (source, destination) in [
            (&runtime.fifo_path, &media.fifo),
            (&runtime.guest_log, &media.guest_log),
        ] {
            if source == destination {
                continue;
            }
            match fs::symlink_metadata(destination) {
                Ok(_) => fs::remove_file(destination)
                    .map_err(|error| state_io(destination, "replace guest media link", error))?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(state_io(destination, "inspect guest media link", error));
                }
            }
            let linked_result = fs::hard_link(source, destination);
            if let Err(error) = linked_result {
                for path in linked {
                    let _ = fs::remove_file(path);
                }
                return Err(state_io(destination, "link effective guest media", error));
            }
            linked.push(destination);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn load_fork_child(
        &self,
        parent_vmstate: &Path,
        parent_quiesce_path: &Path,
        checkpoint: &LandedForkCheckpoint,
        child: &ForkChildCall,
        family: Option<&Arc<FamilyRuntime>>,
        family_mode: bool,
        child_pair: &ChildSocketPair,
        memsnap_binary: &Path,
        child_pins: Option<LifetimeTargetPins>,
        execution_runtime: Option<Box<SandboxRuntime>>,
        preload_only: bool,
    ) -> Result<ForkChildLoad, RuntimeError> {
        let total_started = Instant::now();
        let mut timings = ForkChildTimings::default();
        let config = &child.config;
        let paths = &child.paths;
        let media = sandbox_media_paths(config);
        let manifest = checkpoint.manifest();
        let commit_hex = hash_to_hex(&checkpoint.commit());
        let tree_hex = hash_to_hex(&checkpoint.tree());
        let manifest_hex = hash_to_hex(&manifest);
        let compat = checkpoint.runtime_compat();
        let kill_grace_ms = config.kill_escalation.kill_grace_ms;
        let ready_timeout = config.timeouts.ready_ms;
        let operation_timeout = config.timeouts.operation_ms;

        let mut execution_runtime = execution_runtime;
        let mut pending_pins = execution_runtime
            .as_mut()
            .and_then(|runtime| runtime.target_pins.take())
            .or(child_pins);
        let reused_execution = execution_runtime.is_some();
        let local_vmstate = canonical_vmstate_path(config, &manifest);
        let linked = (|| {
            Self::link_immutable_file(parent_vmstate, &local_vmstate)?;
            let local_quiesce = quiesce_sidecar_path(config, &manifest);
            if parent_quiesce_path.exists() {
                Self::link_immutable_file(parent_quiesce_path, &local_quiesce)
            } else {
                match fs::remove_file(&local_quiesce) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(state_io(&local_quiesce, "remove stale quiesce", error)),
                }
            }
        })();
        if let Err(error) = linked {
            if let Some(mut runtime) = execution_runtime {
                cleanup_failed_fork_child(self, &mut runtime, child, family, &media, kill_grace_ms);
            }
            retain_failed_child_pins(family, pending_pins.take());
            return Err(error);
        }
        timings.vmstate_us = 0;
        let config_started = Instant::now();
        let mut runtime = if let Some(runtime) = execution_runtime {
            *runtime
        } else {
            let fc_prepare_started = Instant::now();
            let prepared = match self.prepare_fc(&child.handle, config, paths, &media) {
                Ok(prepared) => prepared,
                Err(failure) => {
                    if failure.cleanup_unconfirmed {
                        if let Some(pins) = pending_pins.take() {
                            self.retain_target_pins(&child.handle, vec![pins]);
                        }
                    } else {
                        retain_failed_child_pins(family, pending_pins.take());
                    }
                    return Err(failure.error);
                }
            };
            timings.fc_prepare_us = elapsed_us(fc_prepare_started);
            SandboxRuntime::from_prepared(prepared)
        };
        runtime.target_pins = pending_pins.take();
        if !preload_only {
            runtime.execution_intent = None;
        }
        if !reused_execution {
            if let Err(error) = Self::link_fork_guest_media(&runtime, &media) {
                cleanup_failed_fork_child(self, &mut runtime, child, family, &media, kill_grace_ms);
                return Err(error);
            }
            if let Err(error) = write_nydusd_config_with_options(
                config,
                &media.nydusd_config,
                Some(&runtime.fc_api_socket),
                &child.parent_store_layers,
            ) {
                cleanup_failed_fork_child(self, &mut runtime, child, family, &media, kill_grace_ms);
                return Err(error);
            }
            timings.config_us = elapsed_us(config_started);
        }
        let cow_template = if config.mem.is_cow() {
            Some(self.cow_template(config, &child.parent_store_layers, &manifest)?)
        } else {
            None
        };
        let attempt = (|| -> Result<(), RuntimeError> {
            let effective_paths = runtime.effective_paths(paths);
            let fc_handle = runtime
                .firecracker
                .ok_or_else(|| invalid("prepared firecracker process missing"))?;
            if !runtime.snapshot_loaded {
            let serve_started = Instant::now();
            if family_mode {
                let Some(family) = family else {
                    return Err(invalid("family serve runtime missing for family-mode fork"));
                };
                if !is_socket_file(&child_pair.front) || !is_socket_file(&child_pair.backend) {
                    return Err(invalid(format!(
                        "family serve sockets for child {} are not ready",
                        child.handle.sandbox_id.as_str()
                    )));
                }
                if !family.is_running() {
                    return Err(invalid("family serve exited before child load"));
                }
                    if let Some(template) = &cow_template {
                        let index = family
                            .pair_index(&Self::key(&child.handle))
                            .ok_or_else(|| invalid("COW family pair index missing"))?;
                        let export = CowChildExport::open_at(
                            family.serve_handle().identity.pid,
                            index,
                            template.mem_size(),
                        )
                        .map_err(|error| {
                            invalid(format!("open COW family child export: {error}"))
                        })?;
                        export
                            .set_fc_api(&runtime.fc_api_socket)
                            .map_err(|error| invalid(format!("bind COW family FC API: {error}")))?;
                        runtime.cow = Some(export);
                    }
            } else {
                for path in [&child_pair.front, &child_pair.backend] {
                    match probe_unix_socket(path).map_err(RuntimeError::from)? {
                        SocketProbe::Absent => {}
                        SocketProbe::Stale => {
                            clear_stale_socket(path).map_err(RuntimeError::from)?;
                        }
                        SocketProbe::Live => {
                            return Err(invalid(format!(
                                "per-child serve socket {} is live; refusing fork load",
                                path.display()
                            )))
                        }
                        SocketProbe::NotSocket { reason } => {
                            return Err(invalid(format!(
                                "per-child serve socket path {} is not a Unix socket: {reason}",
                                path.display()
                            )))
                        }
                    }
                }
                    let serve_spec = if let Some(template) = &cow_template {
                        memsnap_cow_serve_spec_with_sockets(
                    config,
                    &manifest,
                    memsnap_binary,
                    &child_pair.front,
                    &child_pair.backend,
                    &child.parent_store_layers,
                    &serve_log_path(config),
                            template,
                            &runtime.fc_api_socket,
                        )?
                    } else {
                        memsnap_serve_spec_with_sockets(
                            config,
                            &manifest,
                            memsnap_binary,
                            &child_pair.front,
                            &child_pair.backend,
                            &child.parent_store_layers,
                            &serve_log_path(config),
                        )?
                    };
                let serve_handle = runtime
                    .supervisor
                    .spawn(&serve_spec)
                    .map_err(RuntimeError::from)?;
                runtime.serve = Some(serve_handle);
                runtime.serve_sockets =
                    Some((child_pair.front.clone(), child_pair.backend.clone()));
                merge_spawned_process(
                    &child.handle,
                    paths,
                    "serve",
                    serve_handle,
                    child_pair.front.clone(),
                )?;
                let policy = ReadyPolicy::new(ready_timeout, "memsnap-child-serve-ready")
                    .with_poll_interval_ms(20);
                let front_probe = child_pair.front.clone();
                let back_probe = child_pair.backend.clone();
                runtime
                    .supervisor
                    .wait_ready_with(serve_handle, &policy, |_| {
                        is_socket_file(&front_probe) && is_socket_file(&back_probe)
                    })
                    .map_err(|error| {
                        invalid(format!(
                            "per-child memsnap serve not ready: {error}; log: {}",
                            read_log_tail(&serve_log_path(config), 4096)
                        ))
                    })?;
                    if let Some(template) = &cow_template {
                        let export =
                            CowChildExport::open(serve_handle.identity.pid, template.mem_size())
                                .map_err(|error| {
                                    invalid(format!("open COW child export: {error}"))
                                })?;
                        export
                            .set_fc_api(&runtime.fc_api_socket)
                            .map_err(|error| invalid(format!("bind COW child FC API: {error}")))?;
                        runtime.cow = Some(export);
                    }
            }

            timings.serve_us = elapsed_us(serve_started);
            if !reused_execution {
                let (spawn_us, ready_us) = self.spawn_restore_nydusd(
                    &child.handle,
                    config,
                    paths,
                    &mut runtime,
                    &child_pair.backend,
                    checkpoint.commit(),
                )?;
                timings.nydusd_us = spawn_us + ready_us;
            }

            // Snapshot load with the dual-UFFD backend; VM stays paused until
            // the exact commit pin is verified.
            let load_body = json!({
                "snapshot_path": path_string(&local_vmstate),
                "mem_backend": {
                        "backend_path": cow_template
                            .as_ref()
                            .map(|template| path_string(&template.lower_path()))
                            .unwrap_or_else(|| path_string(&child_pair.front)),
                        "backend_type": if cow_template.is_some() { "Cow" } else { "Uffd" },
                },
                "resume_vm": false,
                "track_dirty_pages": true,
            });
            let load_started = Instant::now();
            let load_result = fc_call_empty(
                &runtime.fc_api_socket,
                "PUT",
                "/snapshot/load",
                Some(&load_body),
                operation_timeout,
                "firecracker-fork-snapshot-load",
            );
            timings.snapshot_load_us = elapsed_us(load_started);
            if let Err(error) = load_result {
                let nydusd_dead = match runtime.nydusd {
                    Some(handle) => runtime
                        .supervisor
                        .reap(handle)
                        .map_err(RuntimeError::from)?
                        .is_some(),
                    None => true,
                };
                let serve_dead = match runtime.serve {
                    Some(handle) => runtime
                        .supervisor
                        .reap(handle)
                        .map_err(RuntimeError::from)?
                        .is_some(),
                    None => family.map(|f| !f.is_running()).unwrap_or(false),
                };
                let fc_dead = runtime
                    .supervisor
                    .reap(fc_handle)
                    .map_err(RuntimeError::from)?
                    .is_some();
                let mut detail = format!("fork snapshot load failed: {error}");
                if nydusd_dead {
                    detail.push_str(&format!(
                        "; child nydusd exited: {} {}",
                        read_log_tail(&media.nydusd_stderr_log, 2048),
                        read_log_tail(&media.nydusd_log, 2048)
                    ));
                }
                if serve_dead {
                    detail.push_str(&format!(
                        "; child memsnap serve exited: {}",
                        read_log_tail(&serve_log_path(config), 2048)
                    ));
                }
                if fc_dead {
                    detail.push_str(&format!(
                        "; child firecracker exited: {}",
                        read_log_tail(&runtime.fc_log, 2048)
                    ));
                }
                return Err(if nydusd_dead || serve_dead {
                    RuntimeError::UffdRegistrationFailed { detail }
                } else {
                    error
                });
            }
            if let Some(exit) = runtime
                .supervisor
                .reap(fc_handle)
                .map_err(RuntimeError::from)?
            {
                return Err(RuntimeError::ChildExited {
                    child: u64::from(fc_handle.identity.pid),
                    status: exit.status_code(),
                });
            }
            if let Some(handle) = runtime.nydusd {
                if let Some(exit) = runtime
                    .supervisor
                    .reap(handle)
                    .map_err(RuntimeError::from)?
                {
                    return Err(RuntimeError::UffdRegistrationFailed {
                        detail: format!(
                            "child nydusd exited after snapshot load (status {}): {} {}",
                            exit.status_code(),
                            read_log_tail(&media.nydusd_stderr_log, 2048),
                            read_log_tail(&media.nydusd_log, 2048)
                        ),
                    });
                }
            }
            if let Some(handle) = runtime.serve {
                if let Some(exit) = runtime
                    .supervisor
                    .reap(handle)
                    .map_err(RuntimeError::from)?
                {
                    return Err(RuntimeError::UffdRegistrationFailed {
                        detail: format!(
                            "child memsnap serve exited after snapshot load (status {}): {}",
                            exit.status_code(),
                            read_log_tail(&serve_log_path(config), 2048)
                        ),
                    });
                }
            }
            if family_mode && family.map(|f| !f.is_running()).unwrap_or(true) {
                return Err(RuntimeError::UffdRegistrationFailed {
                    detail: "family memsnap serve exited during child fork load".into(),
                });
            }
            let repin_started = Instant::now();
            let after_load = fetch_nydusd_status(
                &effective_paths.nydusd_api_socket,
                operation_timeout,
                "fork-status-after-load",
            )?;
            if after_load.branch != config.branch
                || after_load.commit.as_deref() != Some(commit_hex.as_str())
                || after_load.head.as_deref() != Some(tree_hex.as_str())
                || after_load.runtime_snapshot_ref.as_deref() != Some(manifest_hex.as_str())
                || after_load.runtime_compat.as_ref() != Some(compat)
            {
                return Err(RuntimeError::UffdRegistrationFailed {
                    detail: format!(
                        "child nydusd status after fork load mismatch: branch={:?} commit={:?} head={:?} snapshot={:?}",
                        after_load.branch,
                        after_load.commit,
                        after_load.head,
                        after_load.runtime_snapshot_ref
                    ),
                });
            }

            timings.repin_us = elapsed_us(repin_started);
            runtime.snapshot_loaded = true;
            }
            runtime.guest_reader.reset_path(runtime.guest_log.clone());
            runtime.guest_reader.skip_to_end();
            if !preload_only {
                let resume_started = Instant::now();
                fc_call_empty(
                    &runtime.fc_api_socket,
                    "PATCH",
                    "/vm",
                    Some(&json!({"state": "Resumed"})),
                    operation_timeout,
                    "firecracker-fork-resume",
                )?;
                if let Some(cow) = &runtime.cow {
                    cow.mark_resumed()
                        .map_err(|error| invalid(format!("mark COW child resumed: {error}")))?;
                }
                if let Some(exit) = runtime
                    .supervisor
                    .reap(fc_handle)
                    .map_err(RuntimeError::from)?
                {
                    return Err(RuntimeError::ChildExited {
                        child: u64::from(fc_handle.identity.pid),
                        status: exit.status_code(),
                    });
                }
                timings.resume_us = elapsed_us(resume_started);
                runtime.started = true;
                runtime.vm_paused = false;
            } else {
                runtime.started = false;
                runtime.vm_paused = true;
            }
            runtime.capture_seq = 0;
            runtime.memory_base = Some(CheckpointMemoryBase {
                manifest,
                depth: checkpoint.manifest_depth(),
            });
            Ok(())
        })();
        match attempt {
            Ok(()) => {
                timings.total_us = elapsed_us(total_started).max(1);
                Ok(ForkChildLoad { runtime, timings })
            }
            Err(error) => {
                cleanup_failed_fork_child(self, &mut runtime, child, family, &media, kill_grace_ms);
                Err(error)
            }
        }
    }

    fn fork_impl(
        &self,
        call: &BackendCall<'_>,
        parent_checkpoint: &CheckpointRef,
        children: &[ForkChildCall],
    ) -> Result<BackendForkOutcome, RuntimeError> {
        let total_started = Instant::now();
        let mut timings = ForkTimings::default();
        let config = call.config;
        validate_backend_config(config)?;
        if !config.mem.is_live_deferred() {
            return Err(RuntimeError::NotImplemented {
                feature: "fork in fs_only v1 mode (live_deferred only)".into(),
            });
        }
        if children.is_empty() {
            return Err(invalid("fork requires at least one child"));
        }
        parent_checkpoint.validate()?;
        let manifest = parent_checkpoint
            .manifest
            .ok_or_else(|| invalid("fork parent checkpoint requires a landed memory manifest"))?;
        let parent_layers = config_parent_store_layers(config, call.parent_store_layers);
        let checkpoint = {
            let (seeded, seed_wait_us, seed_build_us) = match self.runtime(call.handle) {
                Some(cell) => {
                    let mut runtime = lock_unpoisoned(&cell);
                    runtime.checkpoint_for(config, &parent_layers, parent_checkpoint)
                }
                None => (None, 0, 0),
            };
            timings.seed_wait_us = seed_wait_us;
            timings.seed_build_us = seed_build_us;
            match seeded {
                Some(checkpoint) => checkpoint,
                None => validate_landed_fork_checkpoint_layered(
                    &config.store,
                    &parent_layers,
                    parent_checkpoint,
                )?,
            }
        };
        if checkpoint.manifest() != manifest {
            return Err(invalid(
                "validated fork manifest does not match the requested checkpoint",
            ));
        }
        let parent_vmstate = canonical_vmstate_path(config, &manifest);
        verify_vmstate_tail(&parent_vmstate, &checkpoint.tail_hash(), MAX_VMSTATE_BYTES)?;
        let parent_sources = resolve_nydusd_sources(config)?;
        let family_mode = config.fork_serve == crate::sandbox_runtime::ForkServeMode::Family;
        let expected_chain: Vec<PathBuf> = std::iter::once(config.store.clone())
            .chain(parent_layers.iter().cloned())
            .collect();
        let mut seen_stores: BTreeSet<PathBuf> = BTreeSet::new();
        seen_stores.insert(config.store.clone());
        for layer in &parent_layers {
            if !seen_stores.insert(layer.clone()) {
                return Err(invalid(format!(
                    "parent store layer {} duplicates the primary store or another layer",
                    layer.display()
                )));
            }
        }
        let mut seen_sandbox_dirs: BTreeSet<PathBuf> = BTreeSet::new();
        let mut seen_socket_dirs: BTreeSet<PathBuf> = BTreeSet::new();
        seen_sandbox_dirs.insert(config.sandbox_dir.clone());
        seen_socket_dirs.insert(config.socket_dir.clone());
        let compat = checkpoint.runtime_compat().clone();
        for child in children {
            validate_backend_config(&child.config)?;
            child.config.validate().map_err(config_error)?;
            derived_sockets_checked(&child.config)?;
            if child.handle.sandbox_id == call.handle.sandbox_id {
                return Err(invalid(format!(
                    "fork child {} reuses the parent sandbox id",
                    child.handle.sandbox_id.as_str()
                )));
            }
            if !child.config.mem.is_live_deferred() {
                return Err(invalid("fork child requires capture=live_deferred"));
            }
            if child.config.parent_store.as_deref() != Some(config.store.as_path()) {
                return Err(invalid(format!(
                    "fork child {} parent_store {:?} must equal parent store {}",
                    child.handle.sandbox_id.as_str(),
                    child.config.parent_store,
                    config.store.display()
                )));
            }
            if child.config.branch != config.branch {
                return Err(invalid(format!(
                    "fork child {} branch {:?} must equal parent branch {:?}",
                    child.handle.sandbox_id.as_str(),
                    child.config.branch,
                    config.branch
                )));
            }
            if !seen_stores.insert(child.config.store.clone())
                || child.config.store == config.store
                || parent_layers.contains(&child.config.store)
            {
                return Err(invalid(format!(
                    "fork child {} store {} must be a distinct child-local store",
                    child.handle.sandbox_id.as_str(),
                    child.config.store.display()
                )));
            }
            if !seen_sandbox_dirs.insert(child.config.sandbox_dir.clone())
                || !seen_socket_dirs.insert(child.config.socket_dir.clone())
                || child.config.sandbox_dir == config.socket_dir
                || child.config.socket_dir == config.sandbox_dir
            {
                return Err(invalid(format!(
                    "fork child {} dirs must be distinct from parent and sibling dirs",
                    child.handle.sandbox_id.as_str()
                )));
            }
            if child.parent_store_layers != expected_chain {
                return Err(invalid(format!(
                    "fork child {} parent store chain {:?} does not match the expected nearest-first chain {:?}",
                    child.handle.sandbox_id.as_str(),
                    child.parent_store_layers,
                    expected_chain
                )));
            }
            let fc = child
                .config
                .firecracker
                .as_ref()
                .ok_or_else(|| invalid("fork child requires firecracker settings"))?;
            if u32::from(fc.vcpu_count) != compat.vcpus {
                return Err(invalid(format!(
                    "fork child {} firecracker vcpu_count {} != parent runtime compat vcpus {}",
                    child.handle.sandbox_id.as_str(),
                    fc.vcpu_count,
                    compat.vcpus
                )));
            }
            if fc.mem_size_mib.checked_mul(BYTES_PER_MIB) != Some(checkpoint.mem_size()) {
                return Err(invalid(format!(
                    "fork child {} firecracker mem_size_mib {} != parent manifest mem_size {}",
                    child.handle.sandbox_id.as_str(),
                    fc.mem_size_mib,
                    checkpoint.mem_size()
                )));
            }
            if child.config.agentvfs.dax_window_mib != config.agentvfs.dax_window_mib {
                return Err(invalid(format!(
                    "fork child {} dax_window_mib differs from parent (restored guest holds S_DAX state)",
                    child.handle.sandbox_id.as_str()
                )));
            }
            if child.config.nydusd.request_queues != config.nydusd.request_queues {
                return Err(invalid(format!(
                    "fork child {} nydusd.request_queues differs from parent",
                    child.handle.sandbox_id.as_str()
                )));
            }
            let child_sources = resolve_nydusd_sources(&child.config)?;
            if child_sources.bootstrap != parent_sources.bootstrap
                || child_sources.blobs_dir != parent_sources.blobs_dir
            {
                return Err(invalid(format!(
                    "fork child {} bootstrap/blobs must match the parent fixture",
                    child.handle.sandbox_id.as_str()
                )));
            }
            require_executable(&child.config.nydusd.binary, "fork child nydusd binary")?;
            require_file(&child_sources.bootstrap, "fork child bootstrap")?;
            require_dir(&child_sources.blobs_dir, "fork child blobs_dir")?;
            require_executable(&fc.binary, "fork child firecracker binary")?;
            if !child.config.store.join("version").is_file() {
                return Err(invalid(format!(
                    "fork child {} store {} is not initialized",
                    child.handle.sandbox_id.as_str(),
                    child.config.store.display()
                )));
            }
        }

        // Parent runtime stays alive; capture its process records up front.
        let parent_cell = self
            .runtime(call.handle)
            .ok_or_else(|| invalid("fork parent runtime state missing; start the parent first"))?;
        let parent_processes = {
            let mut parent = lock_unpoisoned(&parent_cell);
            let (running, processes) = parent.process_records(call.paths)?;
            if !running {
                return Err(invalid(
                    "fork parent processes are not all running; refusing fork",
                ));
            }
            processes
        };

        // Preflight every pre-created child runtime and open any warm pool
        // before touching any child or spawning the family serve.
        let execution_count = children
            .iter()
            .filter(|child| child.config.execution_seed.is_some())
            .count();
        if execution_count != 0 && execution_count != children.len() {
            return Err(invalid(
                "a single fork cannot mix execution-seed and legacy children",
            ));
        }
        let mut preloaded_count = 0usize;
        let mut preclaimed_family: Option<Arc<FamilyRuntime>> = None;
        for child in children {
            let Some(cell) = self.runtime(&child.handle) else {
                return Err(invalid(format!(
                    "fork child {} generation {} has no prepared nydusd runtime; pre-create it with Create first",
                    child.handle.sandbox_id.as_str(),
                    child.handle.generation
                )));
            };
            let retained_family = {
                let mut runtime = lock_unpoisoned(&cell);
                if runtime.started
                    || (runtime.execution_intent.is_none() && runtime.firecracker.is_some())
                {
                    return Err(invalid(format!(
                        "fork child {} runtime is started; fork requires a Preparing child",
                        child.handle.sandbox_id.as_str()
                    )));
                }
                if runtime.execution_intent.is_none() && runtime.family.is_some() {
                    return Err(invalid(format!(
                        "fork child {} runtime already belongs to a family",
                        child.handle.sandbox_id.as_str()
                    )));
                }
                match (&runtime.execution_intent, &child.config.execution_seed) {
                    (Some(actual), Some(expected))
                        if actual == expected
                            && actual == parent_checkpoint
                            && runtime
                                .target_pins
                                .as_ref()
                                .is_some_and(LifetimeTargetPins::is_intact) => {}
                    (None, None) if runtime.nydusd.is_some() => {}
                    _ => {
                        return Err(invalid(format!(
                            "fork child {} has no matching intact execution intent or legacy nydusd runtime",
                            child.handle.sandbox_id.as_str()
                        )));
                    }
                }
                if runtime.snapshot_loaded {
                    preloaded_count += 1;
                    if family_mode {
                        let Some(family) = runtime.family.as_ref() else {
                            return Err(invalid(format!(
                                "fork child {} is preloaded without a family",
                                child.handle.sandbox_id.as_str()
                            )));
                        };
                        if !family.is_running() {
                            return Err(invalid(format!(
                                "fork child {} preloaded family is not running",
                                child.handle.sandbox_id.as_str()
                            )));
                        }
                        if let Some(existing) = &preclaimed_family {
                            if existing.identity().serve_id != family.identity().serve_id {
                                return Err(invalid(
                                    "execution children preloaded different family identities",
                                ));
                            }
                        } else {
                            preclaimed_family = Some(Arc::clone(family));
                        }
                    }
                }
                if runtime.execution_intent.is_some() && !runtime.snapshot_loaded {
                    let socket = runtime.family_serve_socket.take();
                    runtime.family.take().map(|family| (family, socket))
                } else {
                    None
                }
            };
            if let Some((family, socket)) = retained_family {
                match family.release_child(&Self::key(&child.handle)) {
                    Ok(true) => self.unregister_family(&family),
                    Ok(false) => {}
                    Err(error) => {
                        let mut runtime = lock_unpoisoned(&cell);
                        runtime.family = Some(family);
                        runtime.family_serve_socket = socket;
                        return Err(error);
                    }
                }
            }
            {
                let mut runtime = lock_unpoisoned(&cell);
                let (healthy, _) = runtime.process_records(&child.paths)?;
                if !healthy {
                    return Err(invalid(format!(
                        "fork child {} execution intent processes are not all running",
                        child.handle.sandbox_id.as_str()
                    )));
                }
            }
            if child.config.pool.fc_warm != 0 && child.config.execution_seed.is_none() {
                let _ = self.ensure_pool(&child.handle, &child.config)?;
            }
        }

        let use_preclaimed = family_mode && preloaded_count == children.len();
        if family_mode && preloaded_count != 0 && preloaded_count != children.len() {
            return Err(invalid(
                "execution preload is incomplete; refusing to resume preloaded children",
            ));
        }

        let memsnap_binary = resolve_memsnap_binary(config)?;
        let child_pairs: Vec<ChildSocketPair> = children
            .iter()
            .map(|child| ChildSocketPair::for_socket_dir(&child.config.socket_dir))
            .collect::<Result<_, _>>()?;

        let family_prep: Option<(ForkFamilyPlan, FamilyServeConfig)> =
            if family_mode && !use_preclaimed {
            let child_handles: Vec<SandboxHandle> =
                children.iter().map(|child| child.handle.clone()).collect();
            let committed = vec![parent_checkpoint.clone()];
            let plan = plan_fork_family(&ForkFamilyRequest {
                op_id: call.op_id,
                parent: call.handle,
                store: &config.store,
                parent_stores: &parent_layers,
                state: SandboxState::Running,
                capture_mode: CaptureMode::LiveDeferred,
                pending: None,
                committed_checkpoints: &committed,
                boundaries_blocked: false,
                busy: false,
                checkpoint: &checkpoint,
                children: &child_handles,
                child_socket_pairs: &child_pairs,
            })?;
            let family_log = config
                .sandbox_dir
                .join(format!("fork-{}", plan.identity.serve_id))
                .join(FAMILY_SERVE_LOG_FILE);
            let family_config = FamilyServeConfig::from_runtime_limits(
                memsnap_binary.clone(),
                family_log,
                &config.timeouts,
                &config.kill_escalation,
            )
            .with_working_dir(config.sandbox_dir.clone());
                let family_config = if config.mem.is_cow() {
                    family_config.with_cow_template(self.cow_template(
                        config,
                        &parent_layers,
                        &checkpoint.manifest(),
                    )?)
                } else {
                    family_config
                };
            Some((plan, family_config))
        } else {
            None
        };

        timings.validate_us = elapsed_us(total_started).saturating_sub(timings.seed_wait_us);
        let pins_started = Instant::now();
        // Acquire the child-lifetime exact-target closure pins on every
        // layer (including ancestor checkpoint closure) before the family
        // serve or any child process can read the layered stores. The pins
        // are moved into each loaded child runtime and dropped only after
        // its processes die; crash leaves stale pins recorded for cleanup.
        let mut child_pin_sets: Vec<Option<LifetimeTargetPins>> =
            Vec::with_capacity(children.len());
        for child in children {
            if child.config.execution_seed.is_some() {
                child_pin_sets.push(None);
                continue;
            }
            match LifetimeTargetPins::acquire(
                &child.config,
                &child.parent_store_layers,
                "fork",
                parent_checkpoint.commit,
                manifest,
            ) {
                Ok(pins) => child_pin_sets.push(Some(pins)),
                Err(error) => {
                    child_pin_sets.clear();
                    return Err(error);
                }
            }
        }
        let child_pins: Vec<Mutex<Option<LifetimeTargetPins>>> =
            child_pin_sets.into_iter().map(Mutex::new).collect();

        timings.pins_us = elapsed_us(pins_started);
        let family_started = Instant::now();
        let prewarmed = if use_preclaimed {
            None
        } else {
            self.runtime(call.handle).and_then(|cell| {
                let mut runtime = lock_unpoisoned(&cell);
                runtime.storage_seed.as_mut().and_then(|seed| {
                    seed.take_prewarmed_family(
                        config,
                        &parent_layers,
                        parent_checkpoint,
                        children.len(),
                    )
                })
            })
        };
        let mut family_arc: Option<Arc<FamilyRuntime>> = if use_preclaimed {
            preclaimed_family
        } else {
            None
        };
        if let Some((serve, pairs)) = prewarmed {
            match Self::link_prewarmed_family_sockets(&pairs, children, &child_pairs) {
                Ok(()) => {
                    let serve_id = serve.identity().serve_id.clone();
                    let identity = serve.process_identity();
                    let claimed = (|| {
                        let pair_indices: Vec<usize> = (0..children.len()).collect();
                        persist_family_serve_for_children_at(
                            children,
                            &child_pairs,
                            &pair_indices,
                            serve.child_sockets().len(),
                            manifest,
                            serve.handle(),
                            &serve_id,
                            serve.log_path(),
                        )?;
                        remove_process_record(
                            &call.paths.state_dir,
                            SEED_SERVE_PROCESS_KEY,
                            identity,
                        )
                    })();
                    if let Err(error) = claimed {
                        self.discard_prewarmed_family(
                            call.handle,
                            &call.paths.state_dir,
                            serve,
                            &child_pairs,
                        );
                        return Err(error);
                    }
                    let refs: BTreeMap<RuntimeKey, PathBuf> = children
                        .iter()
                        .zip(child_pairs.iter())
                        .map(|(child, pair)| (Self::key(&child.handle), pair.front.clone()))
                        .collect();
                    let family = Arc::new(FamilyRuntime::new(serve, refs));
                    self.register_family(&family);
                    family_arc = Some(family);
                }
                Err(error) => {
                    eprintln!(
                        "agentvfs: prewarmed family socket claim failed, using cold family: {error}"
                    );
                    self.discard_prewarmed_family(
                        call.handle,
                        &call.paths.state_dir,
                        serve,
                        &child_pairs,
                    );
                }
            }
        }
        if family_arc.is_none() {
            if let Some((plan, family_config)) = family_prep {
                family_arc = Some(self.spawn_family_serve_for_fork(
                    &plan,
                    family_config,
                    children,
                    &child_pairs,
                    &child_pins,
                )?);
            }
        }

        timings.family_us = elapsed_us(family_started);
        let stop_started = Instant::now();
        // Serial pre-stop of every pre-created nydusd (SIGKILL, no SIGTERM
        // checkpoint side effect); a failure is isolated to that child.
        let mut pre_failures: Vec<Mutex<Option<(RuntimeError, bool)>>> =
            Vec::with_capacity(children.len());
        let execution_runtimes: Vec<Mutex<Option<Box<SandboxRuntime>>>> =
            children.iter().map(|_| Mutex::new(None)).collect();
        for (child_index, child) in children.iter().enumerate() {
            let (stop_result, nydusd_dead) =
                self.stop_precreated_child(child, config.kill_escalation.kill_grace_ms);
            let stop_result = match stop_result {
                Ok(PrecreatedChild::Execution(runtime)) => {
                    *lock_unpoisoned(&execution_runtimes[child_index]) = Some(runtime);
                    Ok(())
                }
                Ok(PrecreatedChild::Legacy(pins)) => {
                    if let Some(pins) = pins {
                        let mut slot = lock_unpoisoned(&child_pins[child_index]);
                        if slot.is_some() {
                            Err(invalid("execution intent produced duplicate child pins"))
                        } else {
                            *slot = Some(pins);
                            Ok(())
                        }
                    } else {
                        Ok(())
                    }
                }
                Err(error) => Err(error),
            };
            let failure = stop_result.err().map(|error| (error, nydusd_dead));
            if failure.is_some() && nydusd_dead {
                let media = sandbox_media_paths(&child.config);
                let _ = cleanup_sandbox_files(&child.paths, &media);
            }
            pre_failures.push(Mutex::new(failure));
        }

        timings.stop_precreated_us = elapsed_us(stop_started);
        let load_started = Instant::now();
        let worker_count = children.len().clamp(1, MAX_FORK_LOAD_THREADS);
        let next_index = std::sync::atomic::AtomicUsize::new(0);
        let results: Mutex<Vec<Option<ForkChildAttempt>>> =
            Mutex::new((0..children.len()).map(|_| None).collect());
        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| loop {
                    let index = next_index.fetch_add(1, Ordering::SeqCst);
                    if index >= children.len() {
                        break;
                    }
                    let child_pins_for_index = lock_unpoisoned(&child_pins[index]).take();
                    let attempt = if let Some((error, nydusd_dead)) =
                        lock_unpoisoned(&pre_failures[index]).take()
                    {
                        if nydusd_dead {
                            match (family_arc.as_ref(), child_pins_for_index) {
                                (Some(family), Some(pins)) => family.hold_pins(vec![pins]),
                                (_, pins) => drop(pins),
                            }
                        } else if let Some(pins) = child_pins_for_index {
                            self.retain_target_pins(&children[index].handle, vec![pins]);
                        }
                        ForkChildAttempt {
                            result: Err(error),
                            load_us: 0,
                            timings: ForkChildTimings::default(),
                        }
                    } else {
                        let started = Instant::now();
                        let result = self.load_fork_child(
                            &parent_vmstate,
                            &quiesce_sidecar_path(config, &manifest),
                            &checkpoint,
                            &children[index],
                            family_arc.as_ref(),
                            family_mode,
                            &child_pairs[index],
                            &memsnap_binary,
                            child_pins_for_index,
                            lock_unpoisoned(&execution_runtimes[index]).take(),
                            false,
                        );
                        let timings = result
                            .as_ref()
                            .map(|load| load.timings.clone())
                            .unwrap_or_default();
                        ForkChildAttempt {
                            result,
                            load_us: elapsed_us(started).max(1),
                            timings,
                        }
                    };
                    let mut guard = lock_unpoisoned(&results);
                    guard[index] = Some(attempt);
                });
            }
        });
        timings.load_us = elapsed_us(load_started);
        let attempts: Vec<ForkChildAttempt> = {
            let mut guard = lock_unpoisoned(&results);
            guard
                .drain(..)
                .map(|attempt| attempt.expect("fork worker completed every child"))
                .collect()
        };

        let mut outcomes: Vec<BackendForkChildOutcome> = Vec::with_capacity(children.len());
        let mut any_loaded = false;
        for (index, (child, attempt)) in children.iter().zip(attempts.into_iter()).enumerate() {
            match attempt.result {
                Ok(load) => {
                    let mut runtime = load.runtime;
                    if let Some(family) = &family_arc {
                        runtime.family = Some(Arc::clone(family));
                        runtime.family_serve_socket = Some(child_pairs[index].front.clone());
                    }
                    let process_check = runtime.process_records(&child.paths);
                    let processes = match process_check {
                        Ok((true, processes)) => Some(processes),
                        _ => None,
                    };
                    if let Some(processes) = processes {
                        let resume_token = ResumeToken::new(format!(
                            "resume-{}-fork-{index}",
                            call.op_id.as_str()
                        ))
                        .map_err(|error| invalid(error.to_string()))?;
                        self.insert_runtime(&child.handle, runtime);
                        any_loaded = true;
                        if child.config.pool.fc_warm != 0 && child.config.execution_seed.is_none() {
                            self.replenish_pool_best_effort(&child.handle, &child.config);
                        }
                        outcomes.push(BackendForkChildOutcome {
                            handle: child.handle.clone(),
                            outcome: ChildForkOutcome::Loaded { resume_token },
                            load_us: attempt.load_us,
                            timings: attempt.timings.clone(),
                            processes,
                        });
                    } else {
                        let error =
                            invalid("fork child processes are not all running after load/resume");
                        let direct_dead = cleanup_failed_fork_child(
                            self,
                            &mut runtime,
                            child,
                            family_arc.as_ref(),
                            &sandbox_media_paths(&child.config),
                            config.kill_escalation.kill_grace_ms,
                        );
                        if let Some(family) = &family_arc {
                            match family.release_child(&Self::key(&child.handle)) {
                                Ok(true) => {
                                    self.unregister_family(family);
                                    if direct_dead {
                                        let _ = self
                                            .remove_recorded_target_pins_safe(&child.config, &[]);
                                    }
                                }
                                Ok(false) => {}
                                Err(error) => {
                                    eprintln!(
                                        "agentvfs: failed child {} family shutdown not confirmed: {error}; pins retained",
                                        child.handle.sandbox_id.as_str()
                                    );
                                }
                            }
                        }
                        self.close_pool(&child.handle);
                        outcomes.push(BackendForkChildOutcome {
                            handle: child.handle.clone(),
                            outcome: ChildForkOutcome::Failed {
                                error: Box::new(error),
                            },
                            load_us: attempt.load_us,
                            timings: attempt.timings.clone(),
                            processes: Vec::new(),
                        });
                    }
                }
                Err(error) => {
                    let processes = if let Some(cell) = self.runtime(&child.handle) {
                        let mut runtime = lock_unpoisoned(&cell);
                        runtime
                            .process_records(&child.paths)
                            .map(|(_, processes)| processes)
                            .unwrap_or_default()
                    } else {
                        let media = sandbox_media_paths(&child.config);
                        let _ = cleanup_sandbox_files(&child.paths, &media);
                        self.close_pool(&child.handle);
                        Vec::new()
                    };
                    if let Some(family) = &family_arc {
                        match family.release_child(&Self::key(&child.handle)) {
                            Ok(true) => self.unregister_family(family),
                            Ok(false) => {}
                            Err(error) => {
                                eprintln!(
                                    "agentvfs: failed child {} family shutdown not confirmed: {error}; pins retained",
                                    child.handle.sandbox_id.as_str()
                                );
                            }
                        }
                    }
                    outcomes.push(BackendForkChildOutcome {
                        handle: child.handle.clone(),
                        outcome: ChildForkOutcome::Failed {
                            error: Box::new(error),
                        },
                        load_us: attempt.load_us,
                        timings: attempt.timings.clone(),
                        processes,
                    });
                }
            }
        }

        let family_serve = if family_mode && any_loaded {
            let family = family_arc.expect("family-mode loaded children own a family runtime");
            self.register_family(&family);
            Some(family.identity().clone())
        } else {
            None
        };
        timings.total_us = elapsed_us(total_started).max(1);
        let timings_us = timings.total_us;
        Ok(BackendForkOutcome {
            children: outcomes,
            family_serve,
            parent_tree: checkpoint.tree(),
            manifest_depth: checkpoint.manifest_depth(),
            runtime_compat: compat,
            timings_us,
            timings,
            parent_processes,
        })
    }
}

fn retain_failed_child_pins(family: Option<&Arc<FamilyRuntime>>, pins: Option<LifetimeTargetPins>) {
    let Some(pins) = pins else {
        return;
    };
    match family {
        Some(family) => family.hold_pins(vec![pins]),
        None => drop(pins),
    }
}

/// Clean up a failed fork child. Returns whether its direct processes were
/// confirmed reaped. Lifetime pins are handed to the family while it stays
/// alive, retained by the backend if a kill is not confirmed, and dropped
/// only once all direct owners are dead.
fn cleanup_failed_fork_child(
    backend: &FirecrackerBackend,
    runtime: &mut SandboxRuntime,
    child: &ForkChildCall,
    family: Option<&Arc<FamilyRuntime>>,
    media: &SandboxMediaPaths,
    kill_grace_ms: u64,
) -> bool {
    let nydusd_identity = runtime.nydusd.map(|handle| handle.identity);
    let direct_error = kill_live_runtime_processes(runtime, &child.config, kill_grace_ms);
    let direct_dead = direct_error.is_none();
    if direct_dead {
        if let Some(identity) = nydusd_identity {
            if runtime.nydusd.is_none() {
                remove_child_nydusd_pin(&child.config, identity.pid);
            }
        }
    }
    let pins = runtime.target_pins.take();
    if direct_dead {
        retain_failed_child_pins(family, pins);
    } else if let Some(pins) = pins {
        backend.retain_target_pins(&child.handle, vec![pins]);
    }
    let _ = cleanup_runtime_effective_files(runtime, &child.config, &child.paths, media);
    if direct_dead && family.is_none() {
        let _ = backend.remove_recorded_target_pins_safe(&child.config, &[]);
    }
    let _ = wait_writer_lock_free(
        &child.config.store,
        Duration::from_millis(kill_grace_ms.clamp(100, 3_000)),
    );
    direct_dead
}

fn validate_backend_config(config: &RuntimeConfigV1) -> Result<(), RuntimeError> {
    config.validate().map_err(config_error)?;
    if config.pool.fc_warm != 0 && config.mem.capture == CaptureMode::FsOnly {
        return Err(RuntimeError::NotImplemented {
            feature: "warm pool in fs_only v1 mode (live_deferred only)".into(),
        });
    }
    if config.pool.fc_warm as usize > MAX_WARM_POOL_CAPACITY {
        return Err(invalid(format!(
            "pool.fc_warm {} exceeds warm pool capacity {MAX_WARM_POOL_CAPACITY}",
            config.pool.fc_warm
        )));
    }
    match config.mem.capture {
        CaptureMode::FsOnly => {
            if std::env::var_os(MEMSERVE_SOCK_ENV).is_some() {
                return Err(invalid(
                    "AGENTVFS_MEMSERVE_SOCK must not be set for the Phase 1 fs_only backend",
                ));
            }
            if config.firecracker.is_none() {
                return Err(invalid("fs_only backend requires firecracker settings"));
            }
        }
        CaptureMode::LiveDeferred => {
            if config.firecracker.is_none() {
                return Err(invalid(
                    "live_deferred backend requires firecracker settings",
                ));
            }
            if config.mem.land != Some(crate::sandbox_runtime::LandModeV1::Deferred) {
                return Err(invalid("live_deferred backend requires mem.land=deferred"));
            }
        }
    }
    Ok(())
}

fn require_executable(path: &Path, label: &str) -> Result<(), RuntimeError> {
    let metadata = fs::metadata(path).map_err(|error| {
        invalid(format!(
            "{label} {} is not accessible: {error}",
            path.display()
        ))
    })?;
    if !metadata.is_file() {
        return Err(invalid(format!(
            "{label} {} is not a regular file",
            path.display()
        )));
    }
    if metadata.permissions().mode() & 0o111 == 0 {
        return Err(invalid(format!(
            "{label} {} is not executable",
            path.display()
        )));
    }
    Ok(())
}

fn require_file(path: &Path, label: &str) -> Result<(), RuntimeError> {
    let metadata = fs::metadata(path).map_err(|error| {
        invalid(format!(
            "{label} {} is not accessible: {error}",
            path.display()
        ))
    })?;
    if !metadata.is_file() {
        return Err(invalid(format!(
            "{label} {} is not a regular file",
            path.display()
        )));
    }
    Ok(())
}

fn require_dir(path: &Path, label: &str) -> Result<(), RuntimeError> {
    let metadata = fs::metadata(path).map_err(|error| {
        invalid(format!(
            "{label} {} is not accessible: {error}",
            path.display()
        ))
    })?;
    if !metadata.is_dir() {
        return Err(invalid(format!(
            "{label} {} is not a directory",
            path.display()
        )));
    }
    Ok(())
}

fn cleanup_failed_start(
    runtime: &mut SandboxRuntime,
    config: &RuntimeConfigV1,
    paths: &SandboxPaths,
    media: &SandboxMediaPaths,
) {
    if let Some(handle) = runtime.firecracker {
        let identity = handle.identity;
        match runtime
            .supervisor
            .kill(handle, config.kill_escalation.kill_grace_ms)
        {
            Ok(_) => {
                runtime.firecracker = None;
                if let Err(error) = remove_process_record(&paths.state_dir, "firecracker", identity)
                {
                    eprintln!("agentvfs: failed to remove killed Start FC record: {error}");
                }
            }
            Err(_) => {
                runtime.firecracker = Some(handle);
            }
        }
    }
    runtime.fifo.take();
    runtime.started = false;
    let _ = remove_fifo_file(&media.fifo);
    let _ = remove_socket_file(&runtime.fc_api_socket);
}

fn cleanup_failed_create(
    runtime: &mut SandboxRuntime,
    config: &RuntimeConfigV1,
    paths: &SandboxPaths,
) {
    if let Some(handle) = runtime.nydusd {
        let identity = handle.identity;
        match runtime
            .supervisor
            .kill(handle, config.kill_escalation.kill_grace_ms)
        {
            Ok(_) => {
                runtime.nydusd = None;
                if let Err(error) = remove_process_record(&paths.state_dir, "nydusd", identity) {
                    eprintln!("agentvfs: failed to remove killed Create nydusd record: {error}");
                }
            }
            Err(_) => {
                runtime.nydusd = Some(handle);
            }
        }
    }
    let _ = remove_socket_file(&paths.vhost_socket);
    let _ = remove_socket_file(&paths.nydusd_api_socket);
    let _ = remove_socket_file(&runtime.fc_api_socket);
}

impl FirecrackerBackend {
    fn start_execution_template(
        &self,
        call: &BackendCall<'_>,
        target: &CheckpointRef,
    ) -> Result<BackendStartOutcome, RuntimeError> {
        let total_started = Instant::now();
        let mut timings = LifecycleTimings::default();
        let config = call.config;
        validate_backend_config(config)?;
        let paths = call.paths;
        let runtime_arc = self
            .runtime(call.handle)
            .ok_or_else(|| invalid("execution template runtime is missing"))?;
        let mut runtime = lock_unpoisoned(&runtime_arc);
        if runtime.started
            || runtime.execution_intent.as_ref() != Some(target)
            || !runtime.snapshot_loaded
            || !runtime
                .target_pins
                .as_ref()
                .is_some_and(LifetimeTargetPins::is_intact)
        {
            return Err(invalid(
                "execution template is not restore-ready with a matching intact intent",
            ));
        }
        let nydusd = runtime
            .nydusd
            .ok_or_else(|| invalid("execution template nydusd is missing"))?;
        let fc_handle = runtime
            .firecracker
            .ok_or_else(|| invalid("execution template Firecracker is missing"))?;
        runtime.ensure_alive(nydusd)?;
        runtime.ensure_alive(fc_handle)?;
        if runtime
            .family
            .as_ref()
            .is_some_and(|family| !family.is_running())
        {
            return Err(invalid("execution template family is not running"));
        }
        let result = (|| -> Result<Vec<ProcessRecord>, RuntimeError> {
            let resume_started = Instant::now();
            fc_call_empty(
                &runtime.fc_api_socket,
                "PATCH",
                "/vm",
                Some(&json!({"state": "Resumed"})),
                config.timeouts.operation_ms,
                "firecracker-execution-template-start",
            )?;
            if let Some(cow) = &runtime.cow {
                cow.mark_resumed()
                    .map_err(|error| invalid(format!("mark COW execution template resumed: {error}")))?;
            }
            timings.instance_start_us = elapsed_us(resume_started);
            if let Some(exit) = runtime
                .supervisor
                .reap(fc_handle)
                .map_err(RuntimeError::from)?
            {
                return Err(RuntimeError::ChildExited {
                    child: u64::from(fc_handle.identity.pid),
                    status: exit.status_code(),
                });
            }
            runtime.execution_intent = None;
            runtime.started = true;
            runtime.vm_paused = false;
            runtime.capture_seq = 0;
            runtime.retained_capture = None;
            let guest_log = runtime.guest_log.clone();
            runtime.guest_reader.reset_path(guest_log);
            runtime.guest_reader.skip_to_end();
            let (processes_running, processes) = runtime.process_records(paths)?;
            if !processes_running {
                return Err(invalid(
                    "execution template processes are not all running after resume",
                ));
            }
            Ok(processes)
        })();
        let processes = match result {
            Ok(processes) => processes,
            Err(error) => {
            let child = ForkChildCall {
                handle: call.handle.clone(),
                config: config.clone(),
                paths: paths.clone(),
                parent_store_layers: call.parent_store_layers.to_vec(),
            };
            let media = sandbox_media_paths(config);
            let family = runtime.family.clone();
            cleanup_failed_fork_child(
                self,
                &mut runtime,
                &child,
                family.as_ref(),
                &media,
                config.kill_escalation.kill_grace_ms,
            );
            if let Some(family) = family {
                    if let Err(release_error) =
                        self.release_execution_family_record(&child, &family)
                    {
                    eprintln!(
                        "agentvfs: execution template start cleanup could not release family: {release_error}"
                    );
                }
            }
            drop(runtime);
            self.remove_runtime(call.handle);
            self.close_pool(call.handle);
            return Err(error);
            }
        };
        timings.total_us = elapsed_us(total_started).max(1);
        Ok(BackendStartOutcome { processes, timings })
    }
}

struct RecoveredFamilyTopology {
    refs: BTreeMap<RuntimeKey, PathBuf>,
    pair_indices: BTreeMap<RuntimeKey, usize>,
    pair_count: usize,
    child_handles: Vec<SandboxHandle>,
    sockets: Vec<ChildSocketPair>,
}

fn scan_recovered_family_topology(
    state_root: &Path,
    serve_id: &str,
    serve_identity: ProcessIdentity,
) -> Result<RecoveredFamilyTopology, RuntimeError> {
    let mut topology = RecoveredFamilyTopology {
        refs: BTreeMap::new(),
        pair_indices: BTreeMap::new(),
        pair_count: 0,
        child_handles: Vec::new(),
        sockets: Vec::new(),
    };
    for entry in fs::read_dir(state_root)
        .map_err(|error| state_io(state_root, "scan COW family state", error))?
    {
        let entry = entry.map_err(|error| {
            state_io(state_root, "read COW family state entry", error)
        })?;
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let store = ProcessStateStore::in_dir(&entry.path());
        let Ok(Some(state)) = store.read() else {
            continue;
        };
        let child_processes_live = ["firecracker", "nydusd"].into_iter().all(|role| {
            state.processes.iter().any(|record| {
                record.role == role
                    && record.status == ProcessStateStatus::Running
                    && record.identity.is_some_and(|identity| {
                        matches!(
                            observe_process(&identity),
                            Ok(ProcessObservation::Running { .. })
                        )
                    })
            })
        });
        if !child_processes_live {
            continue;
        }
        for record in state.processes.iter().filter(|record| {
            record.key == "serve"
                && record.role == "serve"
                && record.status == ProcessStateStatus::Running
        }) {
            let Some(extra) = record.extra.as_ref() else {
                continue;
            };
            if extra["family_serve_id"].as_str() != Some(serve_id) {
                continue;
            }
            if record.identity != Some(serve_identity) {
                return Err(invalid("COW family resume serve identity mismatch"));
            }
            let pair_index = usize::try_from(
                extra["pair_index"]
                    .as_u64()
                    .ok_or_else(|| invalid("COW family resume is missing pair index"))?,
            )
            .map_err(|_| invalid("COW family resume pair index overflows usize"))?;
            let pair_count = usize::try_from(
                extra["pair_count"]
                    .as_u64()
                    .ok_or_else(|| invalid("COW family resume is missing pair count"))?,
            )
            .map_err(|_| invalid("COW family resume pair count overflows usize"))?;
            if topology.pair_count != 0 && topology.pair_count != pair_count {
                return Err(invalid("COW family resume pair count mismatch"));
            }
            topology.pair_count = pair_count;
            let generation = state
                .generation
                .ok_or_else(|| invalid("COW family resume is missing generation"))?;
            let child_key = (state.sandbox_id.as_str().to_string(), generation);
            let front = record
                .socket
                .clone()
                .ok_or_else(|| invalid("COW family resume is missing pair socket"))?;
            if topology
                .refs
                .insert(child_key.clone(), front.clone())
                .is_some()
                || topology
                    .pair_indices
                    .insert(child_key, pair_index)
                    .is_some()
            {
                return Err(invalid("COW family resume has duplicate child refs"));
            }
            topology.child_handles.push(SandboxHandle {
                sandbox_id: crate::sandbox_runtime::SandboxId::new(state.sandbox_id.clone())?,
                generation,
            });
            topology.sockets.push(ChildSocketPair {
                front: front.clone(),
                backend: front.with_file_name(SERVE_BACKEND_SOCKET_NAME),
            });
        }
    }
    Ok(topology)
}

impl FirecrackerBackend {
    #[allow(clippy::too_many_arguments)]
    fn recover_storage_seed(
        &self,
        runtime: &mut SandboxRuntime,
        call: &BackendCall<'_>,
        seed_record: Option<&ProcessRecord>,
        commit: Hash,
        manifest: Hash,
        head: &crate::memsnap::ManifestHead,
        runtime_compat: &RuntimeCompat,
        parent_layers: &[PathBuf],
    ) -> Result<(), RuntimeError> {
        let config = call.config;
        let checkpoint = CheckpointRef {
            commit,
            manifest: Some(manifest),
            generation: call.handle.generation,
        };
        if let Some(record) = seed_record {
            let extra = record
                .extra
                .as_ref()
                .ok_or_else(|| invalid("storage seed resume is missing metadata"))?;
            let recorded_commit = extra["checkpoint_commit"]
                .as_str()
                .and_then(hex_to_hash_strict)
                .ok_or_else(|| invalid("storage seed resume is missing checkpoint commit"))?;
            let recorded_manifest = extra["family_manifest"]
                .as_str()
                .and_then(hex_to_hash_strict)
                .ok_or_else(|| invalid("storage seed resume is missing family manifest"))?;
            if recorded_commit != commit
                || recorded_manifest != manifest
                || extra["checkpoint_generation"].as_u64() != Some(call.handle.generation)
            {
                return Err(invalid("storage seed resume checkpoint mismatch"));
            }
        }
        let template = ForkTemplate::from_published(
            checkpoint,
            head.fs_root,
            head.clone(),
            runtime_compat.clone(),
        )?;
        let pins = LifetimeTargetPins::acquire(config, parent_layers, "seed", commit, manifest)?;
        let shared = self.shared_storage(config, parent_layers)?;
        let mut prewarm_family = None;
        let mut prewarm_pairs = Vec::new();
        let mut prewarm_ready = false;
        let mut execution_family = None;
        if let Some(record) = seed_record {
            let extra = record.extra.as_ref().expect("checked seed metadata");
            let serve_id = extra["family_serve_id"]
                .as_str()
                .ok_or_else(|| invalid("storage seed resume is missing family id"))?;
            let pair_count = usize::try_from(
                extra["pair_count"]
                    .as_u64()
                    .ok_or_else(|| invalid("storage seed resume is missing pair count"))?,
            )
            .map_err(|_| invalid("storage seed resume pair count overflows usize"))?;
            let (children, pairs) = seed_family_topology(config, manifest, pair_count)?;
            let identity = FamilyServeIdentity {
                serve_id: serve_id.to_string(),
                manifest,
            };
            identity.validate()?;
            let log_path = PathBuf::from(
                extra["log"]
                    .as_str()
                    .ok_or_else(|| invalid("storage seed resume is missing family log"))?,
            );
            let serve_identity = record
                .identity
                .ok_or_else(|| invalid("storage seed resume is missing serve identity"))?;
            let execution_seed = extra["execution_seed"].as_bool().unwrap_or(false);
            if execution_seed {
                let family_pins = LifetimeTargetPins::acquire(
                    config,
                    parent_layers,
                    "family-seed",
                    commit,
                    manifest,
                )?;
                let registered = lock_unpoisoned(&self.families).get(serve_id).cloned();
                let family = if let Some(family) = registered {
                    if family.process_identity() != serve_identity
                        || family.identity().manifest != manifest
                    {
                        return Err(invalid("storage seed resume family identity mismatch"));
                    }
                    family.enable_execution_seed(family_pins)?;
                    family
                } else {
                    let state_root = call
                        .paths
                        .state_dir
                        .parent()
                        .ok_or_else(|| invalid("storage seed resume state dir has no root"))?;
                    let topology =
                        scan_recovered_family_topology(state_root, serve_id, serve_identity)?;
                    if topology.pair_count != 0 && topology.pair_count != pair_count {
                        return Err(invalid("storage seed resume pair count mismatch"));
                    }
                    let serve = MemsnapFamilyServe::adopt(
                        ProcessHandle {
                            key: 4,
                            identity: serve_identity,
                        },
                        identity,
                        children,
                        pairs.clone(),
                        log_path,
                        StopPolicy::from(&config.kill_escalation),
                    )?;
                    Arc::new(FamilyRuntime::adopted(
                        serve,
                        topology.refs,
                        topology.pair_indices,
                        pair_count,
                        true,
                        Some(family_pins),
                    )?)
                };
                execution_family = Some(family);
            } else {
                prewarm_family = Some(MemsnapFamilyServe::adopt(
                    ProcessHandle {
                        key: 4,
                        identity: serve_identity,
                    },
                    identity,
                    children,
                    pairs.clone(),
                    log_path,
                    StopPolicy::from(&config.kill_escalation),
                )?);
                prewarm_ready = true;
            }
            prewarm_pairs = pairs;
        }
        runtime.storage_seed = Some(StorageSeed {
            owner: call.handle.clone(),
            store: config.store.clone(),
            parent_layers: parent_layers.to_vec(),
            template,
            pins: Some(pins),
            build_us: 0,
            _shared: shared,
            state_dir: call.paths.state_dir.clone(),
            owner_dir: config.sandbox_dir.clone(),
            prewarm_family,
            prewarm_pairs,
            prewarm_ready,
            prewarm_cleanup_uncertain: false,
            execution_family,
            vmstate: canonical_vmstate_path(config, &manifest),
            quiesce: quiesce_sidecar_path(config, &manifest)
                .exists()
                .then(|| quiesce_sidecar_path(config, &manifest)),
        });
        Ok(())
    }

    fn recapture_cow_pending(
        &self,
        runtime: &mut SandboxRuntime,
        call: &BackendCall<'_>,
        pending: Option<&PendingCheckpointRecord>,
        parent_layers: &[PathBuf],
    ) -> Result<Option<PendingArtifactState>, RuntimeError> {
        let Some(record) = pending else {
            return Ok(None);
        };
        let classified = classify_pending_recovery_artifact(record, parent_layers);
        if classified == PendingArtifactState::ValidatedLandedManifest
            || !matches!(record.state, PendingState::Captured | PendingState::Uncertain)
            || classified != PendingArtifactState::MissingArtifact
            || !record.capture_retained
            || record.is_root
        {
            return Ok(Some(classified));
        }
        let Some(cow) = runtime.cow.as_ref() else {
            return Ok(Some(classified));
        };
        let Some(parent_manifest) = record.dirty_parent else {
            return Ok(Some(classified));
        };
        let Some(fc_handle) = runtime.firecracker else {
            return Ok(Some(classified));
        };
        let config = call.config;
        let result = (|| {
            let upper = cow
                .upper()
                .metadata()
                .map_err(|error| invalid(format!("stat COW recovery upper: {error}")))?;
            let dirty_log = match read_cow_capture_sidecar(config, record, &upper)? {
                Some(dirty_log) => dirty_log,
                None => DirtyUnionLog::parse(
                    &cow.dirty_log_json()
                        .map_err(|error| invalid(format!("read COW recovery bitmap: {error}")))?,
                    Some(record.mem_size),
                )
                .map_err(|error| error.to_runtime_error())?,
            };
            let shape = match record.shape {
                PendingManifestShape::DiffDenseFlatten => DiffManifestShape::DenseFlatten,
                PendingManifestShape::DiffSparse { .. } => DiffManifestShape::Sparse,
                PendingManifestShape::RootDense => {
                    return Err(invalid("cannot recapture a root as a COW diff"));
                }
            };
            let request = DiffCaptureRequest {
                operation_id: record.operation_id.clone(),
                identity: fc_identity_of(&fc_handle),
                pause_seq: record.quiesce.map(|quiesce| quiesce.seq).unwrap_or(1),
                mem_size: record.mem_size,
                fs_root: record.tree,
                vmstate: record.vmstate.clone(),
                store: record.store.clone(),
                memsnap_binary: resolve_memsnap_binary(config)?,
                work_dir: config.sandbox_dir.clone(),
                parent_manifest,
                parent_stores: parent_layers.to_vec(),
                shape,
                dirty_mode: DirtyMode::Union,
                dirty_log: Some(dirty_log),
                timeouts: CaptureTimeouts::from_runtime_config(config),
                hash_threads: None,
                stderr_log: Some(config.sandbox_dir.join(format!(
                    "recover-capture-{}.log",
                    record.operation_id.as_str()
                ))),
            };
            let capture = capture_diff_live_cow(&request, cow)
                .map_err(|error| error.to_runtime_error())?;
            if capture.meta().tail_hash != record.tail_hash {
                return Err(invalid(format!(
                    "rebuilt COW capture tail mismatch: actual={} expected={}",
                    hash_to_hex(&capture.meta().tail_hash),
                    hash_to_hex(&record.tail_hash),
                )));
            }
            if capture.artifact_ref() != record.artifact_ref() {
                return Err(invalid(format!(
                    "rebuilt COW capture does not match pending artifact: actual={} expected={}",
                    hash_to_hex(&capture.artifact_ref().manifest),
                    hash_to_hex(&record.manifest),
                )));
            }
            Ok::<RetainedLiveCapture, RuntimeError>(RetainedLiveCapture::Diff(Box::new(capture)))
        })();
        match result {
            Ok(capture) => {
                runtime.retained_capture = Some(capture);
                Ok(Some(PendingArtifactState::LiveRetainedCapture))
            }
            Err(error) => {
                eprintln!(
                    "agentvfs: COW pending recapture failed for {}: {error}; falling back to teardown recovery",
                    call.handle.sandbox_id.as_str()
                );
                Ok(Some(classified))
            }
        }
    }

    fn adopt_cow_runtime(
        &self,
        call: &BackendCall<'_>,
        paths: &SandboxPaths,
        pending: Option<&PendingCheckpointRecord>,
    ) -> Result<Option<BackendRecoverOutcome>, RuntimeError> {
        let config = call.config;
        if !config.mem.is_cow() {
            return Ok(None);
        }
        if pending.is_some_and(|record| {
            matches!(record.state, PendingState::Lost | PendingState::Invalidated)
        }) {
            return Ok(None);
        }
        let parent_layers = config_parent_store_layers(config, call.parent_store_layers);
        if let Some(cell) = self.runtime(call.handle) {
            let (processes_running, processes, recovered_state, pending_artifact) = {
                let mut runtime = lock_unpoisoned(&cell);
                let (running, processes) = runtime.process_records(paths)?;
                let state = if runtime.execution_intent.is_some() && !runtime.started {
                    SandboxState::Preparing
                } else if pending.is_some_and(|record| {
                    matches!(record.state, PendingState::Captured | PendingState::Uncertain)
                }) {
                    SandboxState::CapturedPending
                } else {
                    SandboxState::Running
                };
                let artifact = pending.map(|record| {
                    if runtime.retained_capture.as_ref().is_some_and(|capture| {
                        capture.artifact_ref() == record.artifact_ref()
                    }) {
                        PendingArtifactState::LiveRetainedCapture
                    } else {
                        classify_pending_recovery_artifact(record, &parent_layers)
                    }
                });
                (running, processes, state, artifact)
            };
            if processes_running
                && (pending_artifact.is_none()
                    || matches!(
                        pending_artifact,
                        Some(PendingArtifactState::ValidatedLandedManifest)
                            | Some(PendingArtifactState::LiveRetainedCapture)
                    ))
            {
                let cas = read_cas_truth(&config.store, &parent_layers, &config.branch)?;
                let recovered_state = if pending.is_some_and(|record| {
                    cas_contains_pending(&cas, record)
                }) {
                    SandboxState::Running
                } else {
                    recovered_state
                };
                return Ok(Some(BackendRecoverOutcome {
                    cas,
                    processes,
                    pending_artifact,
                    recovered_state: Some(recovered_state),
                }));
            }
            return Ok(None);
        }
        let persisted_record = ProcessStateStore::in_dir(&paths.state_dir)
            .read()
            .map_err(RuntimeError::from)?;
        let persisted = persisted_record
            .as_ref()
            .map(|record| record.processes.as_slice())
            .unwrap_or(&[]);
        let serve_record = persisted
            .iter()
            .find(|record| record.key == "serve" && record.role == "serve");
        let seed_record = persisted
            .iter()
            .find(|record| record.key == SEED_SERVE_PROCESS_KEY);
        let Some(fc_record) = persisted.iter().find(|record| record.role == "firecracker") else {
            return Ok(None);
        };
        let Some(nydusd_record) = persisted.iter().find(|record| record.role == "nydusd") else {
            return Ok(None);
        };
        let execution_preparing = config.execution_seed.is_some()
            && fc_record
                .extra
                .as_ref()
                .and_then(|extra| extra["execution_preparing"].as_bool())
                .unwrap_or(false);
        for record in [fc_record, nydusd_record]
            .into_iter()
            .chain(serve_record)
            .chain(seed_record)
        {
            if record.status != ProcessStateStatus::Running
                || record.identity.is_none_or(|identity| {
                    !matches!(
                        observe_process(&identity),
                        Ok(ProcessObservation::Running { .. })
                    )
                })
            {
                return Ok(None);
            }
        }
        let fc_identity = fc_record.identity.expect("checked identity");
        let nydusd_identity = nydusd_record.identity.expect("checked identity");
        let fc_extra = fc_record
            .extra
            .as_ref()
            .ok_or_else(|| invalid("COW resume is missing Firecracker media paths"))?;
        let fifo_path = PathBuf::from(
            fc_extra["fifo"]
                .as_str()
                .ok_or_else(|| invalid("COW resume is missing FIFO path"))?,
        );
        let guest_log = PathBuf::from(
            fc_extra["guest_log"]
                .as_str()
                .ok_or_else(|| invalid("COW resume is missing guest log path"))?,
        );
        let fc_log = PathBuf::from(
            fc_extra["fc_log"]
                .as_str()
                .ok_or_else(|| invalid("COW resume is missing FC log path"))?,
        );
        let fc_api_socket = PathBuf::from(
            fc_extra["fc_api_socket"]
                .as_str()
                .ok_or_else(|| invalid("COW resume is missing FC API path"))?,
        );
        let vhost_socket = PathBuf::from(
            fc_extra["vhost_socket"]
                .as_str()
                .ok_or_else(|| invalid("COW resume is missing vhost socket path"))?,
        );
        let fifo = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fifo_path)
            .map_err(|error| state_io(&fifo_path, "open COW resume FIFO", error))?;
        let mut runtime =
            SandboxRuntime::new(guest_log, vhost_socket, fc_api_socket, fc_log, fifo_path);
        runtime.firecracker = Some(ProcessHandle {
            key: 1,
            identity: fc_identity,
        });
        runtime.nydusd = Some(ProcessHandle {
            key: 2,
            identity: nydusd_identity,
        });
        runtime
            .supervisor
            .adopt(runtime.firecracker.expect("FC handle"))?;
        runtime
            .supervisor
            .adopt(runtime.nydusd.expect("nydusd handle"))?;
        runtime.fifo = Some(fifo);
        runtime.guest_reader.skip_to_end();
        runtime.claimed_slot_dir = fc_extra["claimed_slot_dir"].as_str().map(PathBuf::from);
        runtime.pool_id = fc_extra["pool_id"].as_str().map(str::to_string);
        runtime.started = !execution_preparing;
        runtime.snapshot_loaded = true;
        runtime.vm_paused = execution_preparing
            || pending.is_some_and(|record| record.vm_paused);
        runtime.execution_intent = if execution_preparing {
            config.execution_seed.clone()
        } else {
            None
        };
        let status = fetch_nydusd_status(
            &paths.nydusd_api_socket,
            config.timeouts.operation_ms,
            "cow-resume-status",
        )?;
        if status.branch != config.branch {
            return Err(invalid("COW resume branch mismatch"));
        }
        let status_manifest = status
            .runtime_snapshot_ref
            .and_then(|value| hex_to_hash_strict(&value));
        let manifest = if let Some(record) = pending {
            if status_manifest.is_some_and(|status| status != record.manifest) {
                return Err(invalid("COW resume pending snapshot mismatch"));
            }
            record.manifest
        } else {
            status_manifest.ok_or_else(|| invalid("COW resume nydusd has no memory manifest"))?
        };
        let commit = status
            .commit
            .and_then(|value| hex_to_hash_strict(&value))
            .ok_or_else(|| invalid("COW resume nydusd has no commit"))?;
        if let Some(record) = pending {
            if record.manifest != manifest {
                return Err(invalid("COW resume pending snapshot mismatch"));
            }
        } else if let Some(target) = call.last_published.or(config.execution_seed.as_ref()) {
            if target.commit != commit || target.manifest != Some(manifest) {
                return Err(invalid("COW resume checkpoint identity mismatch"));
            }
        }
        let expected_compat = runtime_compat_for_config(config)?;
        if status
            .runtime_compat
            .as_ref()
            .is_some_and(|compat| compat != &expected_compat)
            || (pending.is_none() && status.runtime_compat.as_ref() != Some(&expected_compat))
        {
            return Err(invalid("COW resume runtime compat mismatch"));
        }
        let needs_recapture = pending.is_some_and(|record| {
            matches!(record.state, PendingState::Captured | PendingState::Uncertain)
                && classify_pending_recovery_artifact(record, &parent_layers)
                    == PendingArtifactState::MissingArtifact
                && record.capture_retained
        });
        let (storage_commit, storage_manifest) = if needs_recapture {
            let Some(base) = call.last_published else {
                return Ok(None);
            };
            (base.commit, base.manifest.expect("published memory manifest"))
        } else {
            (commit, manifest)
        };
        let layers = open_memory_layers_read_only_cfg(&config.store, &parent_layers)?;
        let head = layered_manifest_head(&layers, &storage_manifest)
            .map_err(|error| invalid(format!("COW resume manifest head: {error}")))?;
        runtime.memory_base = Some(CheckpointMemoryBase {
            manifest: storage_manifest,
            depth: head.depth,
        });
        runtime.target_pins = Some(LifetimeTargetPins::acquire(
            config,
            &parent_layers,
            "cow-resume",
            storage_commit,
            storage_manifest,
        )?);
        if serve_record.is_none() || seed_record.is_some() {
            self.recover_storage_seed(
                &mut runtime,
                call,
                seed_record,
                storage_commit,
                storage_manifest,
                &head,
                &expected_compat,
                &parent_layers,
            )?;
        }
        let mem_size = firecracker_mem_bytes(config)?;
        if let Some(serve_record) =
            serve_record.filter(|_| config.fork_serve == ForkServeMode::Family)
        {
            let serve_identity = serve_record.identity.expect("checked identity");
            let extra = serve_record
                .extra
                .as_ref()
                .ok_or_else(|| invalid("COW family resume is missing family metadata"))?;
            let serve_id = extra["family_serve_id"]
                .as_str()
                .ok_or_else(|| invalid("COW family resume is missing family serve id"))?;
            let log_path = PathBuf::from(
                extra["log"]
                    .as_str()
                    .ok_or_else(|| invalid("COW family resume is missing log path"))?,
            );
            let family_manifest = extra["family_manifest"]
                .as_str()
                .and_then(hex_to_hash_strict)
                .ok_or_else(|| invalid("COW family resume is missing family manifest"))?;
            let identity = FamilyServeIdentity {
                serve_id: serve_id.to_string(),
                manifest: family_manifest,
            };
            identity.validate()?;
            let key = FirecrackerBackend::key(call.handle);
            let registered = lock_unpoisoned(&self.families).get(serve_id).cloned();
            let family = if let Some(family) = registered {
                if family.process_identity() != serve_identity
                    || family.identity().manifest != family_manifest
                    || !family.has_ref(&key)
                {
                    return Err(invalid("COW family resume registry identity mismatch"));
                }
                family
            } else {
                let state_root = paths
                    .state_dir
                    .parent()
                    .ok_or_else(|| invalid("COW family resume state dir has no root"))?;
                let topology = scan_recovered_family_topology(state_root, serve_id, serve_identity)?;
                let pair_count = topology.pair_count;
                let family_serve = MemsnapFamilyServe::adopt(
                    ProcessHandle {
                        key: 3,
                        identity: serve_identity,
                    },
                    identity,
                    topology.child_handles,
                    topology.sockets,
                    log_path,
                    StopPolicy::from(&config.kill_escalation),
                )?;
                Arc::new(FamilyRuntime::adopted(
                    family_serve,
                    topology.refs,
                    topology.pair_indices,
                    pair_count,
                    false,
                    None,
                )?)
            };
            let index = family
                .pair_index(&key)
                .ok_or_else(|| invalid("COW family resume pair index missing"))?;
            let export = CowChildExport::open_at(serve_identity.pid, index, mem_size)
                .map_err(|error| invalid(format!("open COW family resume export: {error}")))?;
            export
                .set_fc_api(&runtime.fc_api_socket)
                .map_err(|error| invalid(format!("bind COW family resume FC API: {error}")))?;
            runtime.cow = Some(export);
            runtime.family = Some(family);
        } else if let Some(serve_record) = serve_record {
            let serve_identity = serve_record.identity.expect("checked identity");
            runtime.serve = Some(ProcessHandle {
                key: 3,
                identity: serve_identity,
            });
            runtime
                .supervisor
                .adopt(runtime.serve.expect("serve handle"))?;
            let export = CowChildExport::open(serve_identity.pid, mem_size)
                .map_err(|error| invalid(format!("open COW resume export: {error}")))?;
            export
                .set_fc_api(&runtime.fc_api_socket)
                .map_err(|error| invalid(format!("bind COW resume FC API: {error}")))?;
            runtime.cow = Some(export);
        }
        runtime.family_serve_socket = serve_record.and_then(|record| record.socket.clone());
        runtime.serve_sockets = serve_record.map(|record| {
            (
                record
                    .socket
                    .clone()
                    .unwrap_or_else(|| serve_socket_paths(paths).0),
                serve_socket_paths(paths).1,
            )
        });
        let pending_artifact = self.recapture_cow_pending(
            &mut runtime,
            call,
            pending,
            &parent_layers,
        )?;
        let (processes_running, processes) = runtime.process_records(paths)?;
        if !processes_running {
            return Err(invalid("COW resume processes are not all running"));
        }
        if pending_artifact.is_some_and(|state| {
            !matches!(
                state,
                PendingArtifactState::ValidatedLandedManifest
                    | PendingArtifactState::LiveRetainedCapture
            )
        }) {
            return Ok(None);
        }
        let cas = read_cas_truth(&config.store, &parent_layers, &config.branch)?;
        let mut owners = self.live_target_pin_owner_paths();
        if let Some(pins) = &runtime.target_pins {
            owners.push(pins.owner_path().to_path_buf());
        }
        if let Some(family) = &runtime.family {
            owners.extend(family.held_owner_paths());
        }
        if let Some(seed) = &runtime.storage_seed {
            if let Some(pins) = &seed.pins {
                owners.push(pins.owner_path().to_path_buf());
            }
            if let Some(family) = &seed.execution_family {
                owners.extend(family.held_owner_paths());
            }
        }
        let owner_refs: Vec<&Path> = owners.iter().map(PathBuf::as_path).collect();
        self.remove_recorded_target_pins_safe(config, &owner_refs)?;
        runtime.activate_adopted()?;
        if let Some(family) = &runtime.family {
            self.register_family(family);
        }
        if let Some(family) = runtime
            .storage_seed
            .as_ref()
            .and_then(|seed| seed.execution_family.as_ref())
        {
            self.register_family(family);
        }
        self.insert_runtime(call.handle, runtime);
        let recovered_state = if pending.is_some_and(|record| {
            cas_contains_pending(&cas, record)
        }) {
            SandboxState::Running
        } else if execution_preparing {
            SandboxState::Preparing
        } else if pending.is_some_and(|record| {
            matches!(record.state, PendingState::Captured | PendingState::Uncertain)
        }) {
            SandboxState::CapturedPending
        } else {
            SandboxState::Running
        };
        Ok(Some(BackendRecoverOutcome {
            cas,
            processes,
            pending_artifact,
            recovered_state: Some(recovered_state),
        }))
    }
}

impl SandboxBackend for FirecrackerBackend {
    fn create(&self, call: &BackendCall<'_>) -> Result<BackendCreateOutcome, RuntimeError> {
        let total_started = Instant::now();
        let mut timings = LifecycleTimings::default();
        let config = call.config;
        validate_backend_config(config)?;
        let _ = pool_config_for(call.handle, config)?;
        let parent_layers = config_parent_store_layers(config, call.parent_store_layers);
        for layer in &parent_layers {
            if !layer.join("version").is_file() {
                return Err(invalid(format!(
                    "parent store layer {} is not initialized",
                    layer.display()
                )));
            }
        }
        let paths = call.paths;
        derived_sockets_checked(config)?;
        let media = sandbox_media_paths(config);
        let sources = resolve_nydusd_sources(config)?;
        require_executable(&config.nydusd.binary, "nydusd binary")?;
        require_file(&sources.bootstrap, "nydusd bootstrap")?;
        require_dir(&sources.blobs_dir, "nydusd blobs_dir")?;
        probe_store_writer_lock(&config.store)?;
        cleanup_stale_sockets_for_create(paths)?;
        fs::create_dir_all(&config.sandbox_dir)
            .map_err(|error| state_io(&config.sandbox_dir, "create sandbox_dir", error))?;
        fs::create_dir_all(&config.socket_dir)
            .map_err(|error| state_io(&config.socket_dir, "create socket_dir", error))?;
        fs::create_dir_all(&sources.cache_dir)
            .map_err(|error| state_io(&sources.cache_dir, "create cache_dir", error))?;
        let _ = fs::set_permissions(&config.sandbox_dir, fs::Permissions::from_mode(0o700));
        let _ = fs::set_permissions(&config.socket_dir, fs::Permissions::from_mode(0o700));
        write_nydusd_config_with_options(config, &media.nydusd_config, None, &parent_layers)?;
        if let Some(target) = config.execution_seed.clone() {
            {
                let store = ObjectStore::new_pack(&config.store);
                store.init_layout().map_err(|error| {
                    invalid(format!(
                        "initialize execution-seed store {}: {error}",
                        config.store.display()
                    ))
                })?;
            }
            let pins = LifetimeTargetPins::acquire(
                config,
                &parent_layers,
                "execution",
                target.commit,
                target.manifest.expect("validated execution seed manifest"),
            )?;
            timings.setup_us = elapsed_us(total_started);
            let pool_started = Instant::now();
            let prepared = match self.prepare_fc(call.handle, config, paths, &media) {
                Ok(prepared) => prepared,
                Err(failure) => {
                    if failure.cleanup_unconfirmed {
                        self.retain_target_pins(call.handle, vec![pins]);
                    } else {
                        drop(pins);
                        self.close_pool(call.handle);
                        let _ = cleanup_sandbox_files(paths, &media);
                    }
                    return Err(failure.error);
                }
            };
            timings.pool_us = elapsed_us(pool_started);
            let mut runtime = SandboxRuntime::from_prepared(prepared);
            runtime.execution_intent = Some(target.clone());
            runtime.target_pins = Some(pins);
            let mut preload_in_progress = false;
            let mut preload_family = None;
            let mut execution_runtime = Some(Box::new(runtime));
            let prepared_result = (|| {
                Self::link_fork_guest_media(
                    execution_runtime
                        .as_ref()
                        .expect("execution runtime present"),
                    &media,
                )?;
                write_nydusd_config_with_options(
                    config,
                    &media.nydusd_config,
                    Some(
                        &execution_runtime
                            .as_ref()
                            .expect("execution runtime present")
                            .fc_api_socket,
                    ),
                    &parent_layers,
                )?;
                let (spawn_us, ready_us) = self.spawn_restore_nydusd(
                    call.handle,
                    config,
                    paths,
                    execution_runtime
                        .as_mut()
                        .expect("execution runtime present"),
                    &serve_socket_paths(paths).1,
                    target.commit,
                )?;
                timings.nydusd_spawn_us = spawn_us;
                timings.nydusd_ready_us = ready_us;
                if let Some(template) =
                    self.execution_template_for_child(config, &parent_layers, &target)
                {
                    if config.fork_serve != ForkServeMode::Family || template.family.is_some() {
                        let (family, child_pair) = match template.family {
                            Some(family) => {
                                let pair = self.attach_execution_family(
                                    &template.owner,
                                    &template.state_dir,
                                    template.checkpoint.checkpoint(),
                                    &ForkChildCall {
                                        handle: call.handle.clone(),
                                        config: config.clone(),
                                        paths: paths.clone(),
                                        parent_store_layers: parent_layers.clone(),
                                    },
                                    Arc::clone(&family),
                                    &template.seed_pairs,
                                )?;
                                execution_runtime
                                    .as_mut()
                                    .expect("execution runtime present")
                                    .family = Some(Arc::clone(&family));
                                execution_runtime
                                    .as_mut()
                                    .expect("execution runtime present")
                                    .family_serve_socket = Some(pair.front.clone());
                                (Some(family), pair)
                            }
                            None => (None, ChildSocketPair::for_socket_dir(&config.socket_dir)?),
                        };
                        if let Some(family) = &family {
                            preload_family = Some(Arc::clone(family));
                        }
                        verify_vmstate_tail(
                            &template.vmstate,
                            &template.checkpoint.tail_hash(),
                            MAX_VMSTATE_BYTES,
                        )?;
                        let memsnap_binary = resolve_memsnap_binary(config)?;
                        preload_in_progress = true;
                        execution_runtime = Some(Box::new(
                            self.load_fork_child(
                                &template.vmstate,
                                &template
                                    .quiesce
                                    .clone()
                                    .unwrap_or_else(|| template.vmstate.with_extension("absent")),
                                &template.checkpoint,
                                &ForkChildCall {
                                    handle: call.handle.clone(),
                                    config: config.clone(),
                                    paths: paths.clone(),
                                    parent_store_layers: parent_layers.clone(),
                                },
                                preload_family.as_ref(),
                                config.fork_serve == ForkServeMode::Family,
                                &child_pair,
                                &memsnap_binary,
                                None,
                                execution_runtime.take(),
                                true,
                            )?
                            .runtime,
                        ));
                        preload_in_progress = false;
                    }
                }
                let (processes_running, processes) = execution_runtime
                    .as_mut()
                    .expect("execution runtime present")
                    .process_records(paths)?;
                if !processes_running {
                    return Err(invalid(
                        "execution seed intent is not intact after creation",
                    ));
                }
                Ok(processes)
            })();
            let processes = match prepared_result {
                Ok(processes) => processes,
                Err(error) => {
                    if !preload_in_progress {
                        if let Some(mut runtime) = execution_runtime {
                            self.cleanup_uninstalled_live_runtime(
                                call.handle,
                                &mut runtime,
                                config,
                                paths,
                                &media,
                                config.kill_escalation.kill_grace_ms,
                            );
                        }
                    }
                    if let Some(family) = preload_family {
                        let child = ForkChildCall {
                            handle: call.handle.clone(),
                            config: config.clone(),
                            paths: paths.clone(),
                            parent_store_layers: parent_layers.clone(),
                        };
                        if let Err(release_error) =
                            self.release_execution_family_record(&child, &family)
                        {
                            eprintln!(
                                "agentvfs: execution preload family release failed: {release_error}"
                            );
                        }
                    }
                    self.close_pool(call.handle);
                    return Err(error);
                }
            };
            timings.total_us = elapsed_us(total_started).max(1);
            let runtime = execution_runtime.expect("execution runtime must be returned");
            self.insert_runtime(call.handle, *runtime);
            return Ok(BackendCreateOutcome { processes, timings });
        }
        let spec = nydusd_process_spec(config, paths)?;
        timings.setup_us = elapsed_us(total_started);
        let spawn_started = Instant::now();
        let mut runtime = SandboxRuntime::new(
        media.guest_log.clone(),
        paths.vhost_socket.clone(),
        paths.firecracker_api_socket.clone(),
        media.firecracker_log.clone(),
        media.fifo.clone(),
    );
        let handle = runtime
            .supervisor
            .spawn(&spec)
            .map_err(RuntimeError::from)?;
        runtime.nydusd = Some(handle);
        timings.nydusd_spawn_us = elapsed_us(spawn_started);
        let ready_started = Instant::now();
        if let Err(error) = merge_spawned_process(
            call.handle,
            paths,
            "nydusd",
            handle,
            paths.vhost_socket.clone(),
        ) {
            cleanup_failed_create(&mut runtime, config, paths);
            return Err(error);
        }
        let ready_timeout = config.timeouts.ready_ms;
        let probe_timeout = ready_timeout.clamp(50, 500);
        let policy = ReadyPolicy::new(ready_timeout, "nydusd-ready").with_poll_interval_ms(20);
        let vhost = paths.vhost_socket.clone();
        let api = paths.nydusd_api_socket.clone();
        let branch = config.branch.clone();
        let ready = runtime.supervisor.wait_ready_with(handle, &policy, |_| {
            if !is_socket_file(&vhost) || !is_socket_file(&api) {
                return false;
            }
            match unix_http_checked_json(
                &api,
                "GET",
                "/api/v2/agentvfs/status",
                None,
                probe_timeout,
            ) {
                Ok(value) => value.get("branch").and_then(Value::as_str) == Some(branch.as_str()),
                Err(_) => false,
            }
        });
        if let Err(error) = ready {
            let stderr_tail = read_log_tail(&media.nydusd_stderr_log, 4096);
            let log_tail = read_log_tail(&media.nydusd_log, 4096);
            let detail = format!("{stderr_tail}\n{log_tail}");
            cleanup_failed_create(&mut runtime, config, paths);
            if detail.contains("already has a live writer") {
                return Err(RuntimeError::WriterLeaseHeld {
                    detail: format!("nydusd refused store writer.lock: {detail}"),
                });
            }
            return Err(RuntimeError::from(error));
        }
        let status =
            match fetch_nydusd_status(&paths.nydusd_api_socket, ready_timeout, "nydusd-status") {
                Ok(status) => status,
                Err(error) => {
                    cleanup_failed_create(&mut runtime, config, paths);
                    return Err(error);
                }
            };
        if status.branch != config.branch {
            cleanup_failed_create(&mut runtime, config, paths);
            return Err(invalid(format!(
                "nydusd mounted branch {:?}, expected {:?}",
                status.branch, config.branch
            )));
        }
        let (processes_running, processes) = runtime.process_records(paths)?;
        if !processes_running {
            cleanup_failed_create(&mut runtime, config, paths);
            return Err(RuntimeError::ChildExited {
                child: u64::from(handle.identity.pid),
                status: 0,
            });
        }
        timings.nydusd_ready_us = elapsed_us(ready_started);
        let pool_started = Instant::now();
        if let Err(error) = self.replenish_pool(call.handle, config) {
            cleanup_failed_create(&mut runtime, config, paths);
            self.close_pool(call.handle);
            let _ = wait_writer_lock_free(
                &config.store,
                Duration::from_millis(config.kill_escalation.kill_grace_ms.clamp(100, 5_000)),
            );
            return Err(error);
        }
        timings.pool_us = elapsed_us(pool_started);
        timings.total_us = elapsed_us(total_started);
        self.insert_runtime(call.handle, runtime);
        Ok(BackendCreateOutcome { processes, timings })
    }

    fn start(&self, call: &BackendCall<'_>) -> Result<BackendStartOutcome, RuntimeError> {
        let total_started = Instant::now();
        let mut timings = LifecycleTimings::default();
        let config = call.config;
        validate_backend_config(config)?;
        if let Some(target) = config.execution_seed.clone() {
            return self.start_execution_template(call, &target);
        }
        let paths = call.paths;
        let media = sandbox_media_paths(config);
        let fc = config
            .firecracker
            .as_ref()
            .ok_or_else(|| invalid("fs_only backend requires firecracker settings"))?;
        require_executable(&fc.binary, "firecracker binary")?;
        require_file(&fc.kernel_image, "firecracker kernel_image")?;
        if let Some(initrd) = &fc.initrd {
            require_file(initrd, "firecracker initrd")?;
        }
        let runtime_arc = self
            .runtime(call.handle)
            .ok_or_else(|| invalid("sandbox runtime state missing; create the sandbox first"))?;
        let mut runtime = lock_unpoisoned(&runtime_arc);
        let nydusd_handle = runtime
            .nydusd
            .ok_or_else(|| invalid("nydusd process is not running"))?;
        runtime.ensure_alive(nydusd_handle)?;
        ensure_fifo(&media.fifo)?;
        let fifo = open_fifo_nonblocking(&media.fifo)?;
        runtime.fifo = Some(fifo);
        let effective_paths = runtime.effective_paths(paths);
        let spec = match runtime.fifo.as_ref() {
            Some(fifo) => firecracker_process_spec(
                config,
                &effective_paths,
                fifo,
                call.handle.sandbox_id.as_str(),
            )?,
            None => unreachable!("fifo just installed"),
        };
        timings.setup_us = elapsed_us(total_started);
        let spawn_started = Instant::now();
        let fc_handle = match runtime.supervisor.spawn(&spec) {
            Ok(handle) => handle,
            Err(error) => {
                cleanup_failed_start(&mut runtime, config, paths, &media);
                return Err(RuntimeError::from(error));
            }
        };
        runtime.firecracker = Some(fc_handle);
        timings.fc_spawn_us = elapsed_us(spawn_started);
        let api_ready_started = Instant::now();
        if let Err(error) = merge_spawned_process(
            call.handle,
            paths,
            "firecracker",
            fc_handle,
            runtime.fc_api_socket.clone(),
        ) {
            cleanup_failed_start(&mut runtime, config, paths, &media);
            return Err(error);
        }
        let ready_timeout = config.timeouts.ready_ms;
        let api_socket = runtime.fc_api_socket.clone();
        let socket_policy =
            ReadyPolicy::new(ready_timeout, "firecracker-api-socket").with_poll_interval_ms(20);
        let socket_ready = runtime
            .supervisor
            .wait_ready_with(fc_handle, &socket_policy, |_| is_socket_file(&api_socket));
        if let Err(error) = socket_ready {
            cleanup_failed_start(&mut runtime, config, paths, &media);
            return Err(RuntimeError::from(error));
        }
        timings.fc_api_ready_us = elapsed_us(api_ready_started);
        let mut machine = json!({
            "vcpu_count": fc.vcpu_count,
            "mem_size_mib": fc.mem_size_mib,
        });
        if config.mem.is_live_deferred() {
            machine["track_dirty_pages"] = json!(true);
        }
        let mut boot = json!({
            "kernel_image_path": path_string(&fc.kernel_image),
            "boot_args": fc.boot_args_or_default(),
        });
        if let Some(initrd) = &fc.initrd {
            boot["initrd_path"] = json!(path_string(initrd));
        }
        let mut fs_body = json!({
            "fs_id": "agentvfs",
            "socket": NYDUSD_VHOST_SOCKET_NAME,
            "tag": "agentvfs",
        });
        if config.nydusd.request_queues != 1 {
            fs_body["num_request_queues"] = json!(config.nydusd.request_queues);
        }
        if let Some(dax_window_mib) = config.agentvfs.dax_window_mib {
            fs_body["dax_window_size_mib"] = json!(dax_window_mib);
        }
        let fc_api_socket = runtime.fc_api_socket.clone();
        let configure = (|| -> Result<(), RuntimeError> {
            let phase_started = Instant::now();
            fc_call(
                &fc_api_socket,
                "PUT",
                "/machine-config",
                Some(&machine),
                ready_timeout,
                "firecracker-config",
            )?;
            timings.machine_config_us = elapsed_us(phase_started);
            let phase_started = Instant::now();
            fc_call(
                &fc_api_socket,
                "PUT",
                "/boot-source",
                Some(&boot),
                ready_timeout,
                "firecracker-config",
            )?;
            timings.boot_source_us = elapsed_us(phase_started);
            let phase_started = Instant::now();
            fc_call(
                &fc_api_socket,
                "PUT",
                "/fs/agentvfs",
                Some(&fs_body),
                ready_timeout,
                "firecracker-config",
            )?;
            timings.fs_attach_us = elapsed_us(phase_started);
            let phase_started = Instant::now();
            fc_call(
                &fc_api_socket,
                "PUT",
                "/actions",
                Some(&json!({"action_type": "InstanceStart"})),
                ready_timeout,
                "firecracker-config",
            )?;
            timings.instance_start_us = elapsed_us(phase_started);
            Ok(())
        })();
        if let Err(error) = configure {
            cleanup_failed_start(&mut runtime, config, paths, &media);
            return Err(error);
        }
        let guest_log = media.guest_log.clone();
        let guest_policy =
            ReadyPolicy::new(ready_timeout, "firecracker-guest").with_poll_interval_ms(20);
        let guest_ready_started = Instant::now();
        let guest_ready = runtime
            .supervisor
            .wait_ready_with(fc_handle, &guest_policy, |_| {
                file_contains_bytes(&guest_log, GUEST_READY_MARKER.as_bytes())
            });
        if let Err(error) = guest_ready {
            cleanup_failed_start(&mut runtime, config, paths, &media);
            return Err(RuntimeError::from(error));
        }
        timings.guest_ready_us = elapsed_us(guest_ready_started);
        if let Err(error) = runtime.ensure_alive(nydusd_handle) {
            cleanup_failed_start(&mut runtime, config, paths, &media);
            return Err(error);
        }
        runtime.guest_reader.reset_path(media.guest_log.clone());
        runtime.guest_reader.skip_to_end();
        runtime.started = true;
        runtime.capture_seq = 0;
        runtime.vm_paused = false;
        runtime.retained_capture = None;
        runtime.serve = None;
        runtime.serve_sockets = None;
        runtime.memory_base = None;
        runtime.join_seed_build();
        runtime.storage_seed = None;
        let (processes_running, processes) = runtime.process_records(paths)?;
        if !processes_running {
            cleanup_failed_start(&mut runtime, config, paths, &media);
            return Err(RuntimeError::ChildExited {
                child: u64::from(fc_handle.identity.pid),
                status: 0,
            });
        }
        timings.total_us = elapsed_us(total_started);
        Ok(BackendStartOutcome { processes, timings })
    }

    fn status(&self, call: &BackendCall<'_>) -> Result<BackendStatusOutcome, RuntimeError> {
        let config = call.config;
        validate_backend_config(config)?;
        let paths = call.paths;
        if let Some(runtime_arc) = self.runtime(call.handle) {
            let mut runtime = lock_unpoisoned(&runtime_arc);
            let (processes_running, processes) = runtime.process_records(paths)?;
            return Ok(BackendStatusOutcome {
                processes_running,
                processes,
            });
        }
        let persisted = read_persisted_processes(paths);
        let mut processes = Vec::with_capacity(persisted.len());
        for record in persisted {
            let status = match &record.identity {
                Some(identity) => match observe_process(identity).map_err(RuntimeError::from)? {
                    ProcessObservation::Running { .. } => ProcessStateStatus::Running,
                    ProcessObservation::Zombie { .. } => ProcessStateStatus::Exited,
                    ProcessObservation::Gone | ProcessObservation::PidReused { .. } => {
                        ProcessStateStatus::Stopped
                    }
                },
                None => ProcessStateStatus::Stopped,
            };
            processes.push(ProcessRecord {
                key: record.key,
                role: record.role,
                status,
                identity: record.identity,
                socket: record.socket,
                extra: record.extra,
            });
        }
        Ok(BackendStatusOutcome {
            processes_running: false,
            processes,
        })
    }

    fn checkpoint(&self, call: &BackendCall<'_>) -> Result<BackendCheckpointOutcome, RuntimeError> {
        let config = call.config;
        validate_backend_config(config)?;
        if config.mem.is_live_deferred() {
            return Err(invalid(
                "live_deferred checkpoints use the live transaction boundary, not the fs_only verb",
            ));
        }
        let paths = call.paths;
        let runtime_arc = self
            .runtime(call.handle)
            .ok_or_else(|| invalid("sandbox runtime state missing"))?;
        let mut runtime = lock_unpoisoned(&runtime_arc);
        if !runtime.started {
            return Err(invalid("firecracker is not started"));
        }
        let nydusd_handle = runtime
            .nydusd
            .ok_or_else(|| invalid("nydusd process is not running"))?;
        let fc_handle = runtime
            .firecracker
            .ok_or_else(|| invalid("firecracker process is not running"))?;
        runtime.ensure_alive(nydusd_handle)?;
        runtime.ensure_alive(fc_handle)?;
        let operation_timeout = config.timeouts.operation_ms;
        let total_started = Instant::now();
        let pause_started = Instant::now();
        fc_call(
            &runtime.fc_api_socket,
            "PATCH",
            "/vm",
            Some(&json!({"state": "Paused"})),
            operation_timeout,
            "firecracker-pause",
        )?;
        let pause_us = elapsed_us(pause_started);
        let fs_started = Instant::now();
        let checkpoint_result = (|| -> Result<(Hash, Hash), RuntimeError> {
            let value = unix_http_checked_json(
                &paths.nydusd_api_socket,
                "POST",
                "/api/v2/agentvfs/checkpoint",
                None,
                operation_timeout,
            )
            .map_err(|error| http_error_to_runtime(error, "checkpoint"))?;
            let root_hex = value
                .get("root")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("checkpoint response missing root"))?;
            let commit_hex = value
                .get("commit")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("checkpoint response missing commit"))?;
            let tree_root = parse_hash_hex(root_hex, "checkpoint root")?;
            let commit = parse_hash_hex(commit_hex, "checkpoint commit")?;
            Ok((commit, tree_root))
        })();
        let prepare_fs_us = elapsed_us(fs_started);
        let resume_started = Instant::now();
        let resume_result = fc_call(
            &runtime.fc_api_socket,
            "PATCH",
            "/vm",
            Some(&json!({"state": "Resumed"})),
            operation_timeout,
            "firecracker-resume",
        );
        let resume_us = elapsed_us(resume_started);
        let (commit, tree_root) = match (checkpoint_result, resume_result) {
            (Ok(values), Ok(_)) => values,
            (Err(error), Ok(_)) => return Err(error),
            (Ok(_), Err(resume_error)) => {
                return Err(invalid(format!(
                    "checkpoint committed in CAS but FC resume failed: {resume_error}"
                )))
            }
            (Err(error), Err(resume_error)) => {
                return Err(invalid(format!(
                "{error}; additionally FC resume after checkpoint failure failed: {resume_error}"
            )))
            }
        };
        let status = fetch_nydusd_status(
            &paths.nydusd_api_socket,
            operation_timeout,
            "checkpoint-status",
        )?;
        let commit_hex = hash_to_hex(&commit);
        let root_hex = hash_to_hex(&tree_root);
        if status.branch != config.branch
            || status.commit.as_deref() != Some(commit_hex.as_str())
            || status.head.as_deref() != Some(root_hex.as_str())
        {
            return Err(invalid(format!(
                "nydusd status after checkpoint mismatch: branch={:?} commit={:?} head={:?}, expected branch={:?} commit={commit_hex} head={root_hex}",
                status.branch, status.commit, status.head, config.branch
            )));
        }
        let total_us = elapsed_us(total_started);
        let lineage_advanced = !call
            .committed_checkpoints
            .iter()
            .any(|checkpoint| checkpoint.commit == commit);
        let (_, processes) = runtime.process_records(paths)?;
        Ok(BackendCheckpointOutcome {
            commit,
            tree_root,
            timings: CheckpointTimings {
                pause_us,
                prepare_fs_us,
                resume_us,
                total_us,
                ..CheckpointTimings::default()
            },
            lineage_advanced,
            processes,
        })
    }

    fn rollback_inplace(
        &self,
        call: &BackendCall<'_>,
        target: &CheckpointRef,
    ) -> Result<BackendRollbackOutcome, RuntimeError> {
        self.rollback_guest(call, target, 0, None)
    }

    fn rollback_guest(
        &self,
        call: &BackendCall<'_>,
        target: &CheckpointRef,
        guest_seq: u64,
        resume_step: Option<u64>,
    ) -> Result<BackendRollbackOutcome, RuntimeError> {
        let config = call.config;
        validate_backend_config(config)?;
        target.validate()?;
        let parent_layers = config_parent_store_layers(config, call.parent_store_layers);
        let mut rollback_pins: Option<LayeredTargetPins> = None;
        let live_target: Option<(Hash, Hash)> = if config.mem.is_live_deferred() {
            let manifest = target.manifest.ok_or_else(|| {
                invalid("live_deferred rollback target must carry a landed memory manifest")
            })?;
            if !config.store.join("version").exists() {
                return Err(invalid(format!(
                    "store {} is not initialized",
                    config.store.display()
                )));
            }
            let store = open_object_store_read_only_layered(&config.store, &parent_layers)?;
            let tag = store.object_tag(&target.commit).map_err(|error| {
                invalid(format!(
                    "rollback target commit {}: {error}",
                    hash_to_hex(&target.commit)
                ))
            })?;
            if tag.as_slice() != COMMIT_TAG {
                return Err(invalid(format!(
                    "live_deferred rollback target {} is not a commit object",
                    hash_to_hex(&target.commit)
                )));
            }
            let commit = store.read_commit(&target.commit).map_err(|error| {
                invalid(format!(
                    "read rollback target commit {}: {error}",
                    hash_to_hex(&target.commit)
                ))
            })?;
            if commit.runtime_snapshot_ref != Some(manifest) {
                return Err(invalid(format!(
                    "rollback target commit {} runtime_snapshot_ref does not equal manifest {}",
                    hash_to_hex(&target.commit),
                    hash_to_hex(&manifest)
                )));
            }
            if commit.runtime_compat.is_none() {
                return Err(invalid(format!(
                    "rollback target commit {} has no runtime compat",
                    hash_to_hex(&target.commit)
                )));
            }
            let layers = open_memory_layers_read_only_cfg(&config.store, &parent_layers).map_err(
                |error| {
                    invalid(format!(
                        "open memory store {} for rollback: {error}",
                        config.store.display()
                    ))
                },
            )?;
            let head = layered_manifest_head(&layers, &manifest)
                .map_err(|error| invalid(format!("rollback manifest head: {error}")))?;
            if !head.is_fc() || head.block_count != 1 {
                return Err(invalid(
                    "rollback target manifest is not the single-block FC shape",
                ));
            }
            if head.fs_root != commit.tree {
                return Err(invalid(format!(
                    "rollback manifest fs_root {} != commit tree {}",
                    hash_to_hex(&head.fs_root),
                    hash_to_hex(&commit.tree)
                )));
            }
            layered_verify_closure(&layers, &[manifest])
                .map_err(|error| invalid(format!("rollback manifest closure: {error}")))?;
            rollback_pins = Some(LayeredTargetPins::acquire(
                &config.store,
                &parent_layers,
                "rollback",
                &[target.commit, commit.tree, manifest],
            )?);
            Some((manifest, commit.tree))
        } else {
            if target.manifest.is_some() {
                return Err(invalid(
                    "fs_only rollback target must not carry a memory manifest",
                ));
            }
            None
        };
        let _rollback_pins = rollback_pins;
        let paths = call.paths;
        let runtime_arc = self
            .runtime(call.handle)
            .ok_or_else(|| invalid("sandbox runtime state missing"))?;
        let mut runtime = lock_unpoisoned(&runtime_arc);
        if !runtime.started {
            return Err(invalid("firecracker is not started"));
        }
        let nydusd_handle = runtime
            .nydusd
            .ok_or_else(|| invalid("nydusd process is not running"))?;
        let fc_handle = runtime
            .firecracker
            .ok_or_else(|| invalid("firecracker process is not running"))?;
        runtime.ensure_alive(nydusd_handle)?;
        runtime.ensure_alive(fc_handle)?;
        let operation_timeout = config.timeouts.operation_ms;
        let quiesce_timeout = config.timeouts.quiesce_ms;
        let total_started = Instant::now();
        let seq = if guest_seq == 0 {
            runtime.rollback_seq = runtime.rollback_seq.wrapping_add(1).max(1);
            runtime.rollback_seq
        } else {
            guest_seq
        };
        let drain_started = Instant::now();
        if guest_seq == 0 {
            runtime.drain_guest(seq, quiesce_timeout)?;
        } else {
            runtime.wait_guest_drain(seq, quiesce_timeout)?;
        }
        let drain_us = elapsed_us(drain_started);
        let commit_hex = hash_to_hex(&target.commit);
        let fs_started = Instant::now();
        let rollback_result = (|| -> Result<(), RuntimeError> {
            let body = json!({
                "root": commit_hex,
                "include_delta": !config.mem.is_live_deferred(),
                "include_rb_pack": false,
            })
            .to_string();
            let value = unix_http_checked_json(
                &paths.nydusd_api_socket,
                "POST",
                "/api/v2/agentvfs/rollback",
                Some(&body),
                operation_timeout,
            )
            .map_err(|error| http_error_to_runtime(error, "rollback"))?;
            let head = value
                .get("head")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("rollback response missing head"))?;
            let branch = value
                .get("branch")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("rollback response missing branch"))?;
            if head != commit_hex {
                return Err(invalid(format!(
                    "rollback response head {head} != target commit {commit_hex}"
                )));
            }
            if branch != config.branch {
                return Err(invalid(format!(
                    "rollback response branch {branch} != mounted branch {}",
                    config.branch
                )));
            }
            if !config.mem.is_live_deferred()
                && value
                    .get("delta")
                    .and_then(Value::as_object)
                    .and_then(|delta| delta.get("ops"))
                    .and_then(Value::as_array)
                    .is_none()
            {
                return Err(invalid("fs_only rollback response is missing delta.ops"));
            }
            let status = if config.mem.is_live_deferred() {
                Some(fetch_nydusd_status(
                    &paths.nydusd_api_socket,
                    operation_timeout,
                    "rollback-status",
                )?)
            } else {
                None
            };
            if let Some(status) = status.as_ref() {
                if status.branch != config.branch
                    || status.commit.as_deref() != Some(commit_hex.as_str())
                {
                    return Err(invalid(format!(
                        "nydusd status after rollback mismatch: branch={:?} commit={:?}, expected branch={:?} commit={commit_hex}",
                        status.branch, status.commit, config.branch
                    )));
                }
            }
            if let Some((manifest, tree)) = live_target {
                let status = status.as_ref().expect("live rollback status");
                let manifest_hex = hash_to_hex(&manifest);
                let tree_hex = hash_to_hex(&tree);
                if status.runtime_snapshot_ref.as_deref() != Some(manifest_hex.as_str()) {
                    return Err(invalid(format!(
                        "nydusd status after live rollback runtime_snapshot_ref {:?} != target manifest {manifest_hex}",
                        status.runtime_snapshot_ref
                    )));
                }
                if status.head.as_deref() != Some(tree_hex.as_str()) {
                    return Err(invalid(format!(
                        "nydusd status after live rollback head {:?} != target tree {tree_hex}",
                        status.head
                    )));
                }
            }
            Ok(())
        })();
        let fs_us = elapsed_us(fs_started);
        if let Err(error) = rollback_result {
            // Release the drained guest best-effort so it does not sit until
            // its watchdog fires; the operation still fails.
            let _ = runtime.write_guest_line(
                &format!("GO {seq} - lin:inplace{seq}"),
                quiesce_timeout.min(5_000),
            );
            return Err(error);
        }
        let resume_started = Instant::now();
        if guest_seq == 0 {
            runtime.go_guest(seq, quiesce_timeout)?;
        } else {
            let resume = resume_step
                .map(|step| step.to_string())
                .unwrap_or_else(|| "-".into());
            runtime.write_guest_line(
                &format!("GO {seq} {resume} lin:inplace{seq}"),
                quiesce_timeout.min(5_000),
            )?;
        }
        let resume_us = elapsed_us(resume_started);
        let total_us = elapsed_us(total_started);
        let resume_token =
            ResumeToken::new(format!("resume-{}-inplace-{seq}", call.op_id.as_str()))
                .map_err(|error| invalid(error.to_string()))?;
        let (_, processes) = runtime.process_records(paths)?;
        Ok(BackendRollbackOutcome {
            generation: call.handle.generation,
            resume_token,
            timings: RecoveryTimings {
                drain_us,
                fs_us,
                resume_us,
                total_us,
                ..RecoveryTimings::default()
            },
            processes,
        })
    }

    fn stop(&self, call: &BackendCall<'_>) -> Result<BackendStopOutcome, RuntimeError> {
        let config = call.config;
        validate_backend_config(config)?;
        let paths = call.paths;
        let media = sandbox_media_paths(config);
        if config.mem.is_live_deferred() {
            return self.stop_or_kill_live(call, config, paths, &media);
        }
        let policy = StopPolicy::from(&config.kill_escalation);
        let mut records: Vec<ProcessRecord> = Vec::new();
        let mut cleanup_error: Option<RuntimeError> = None;
        if let Some(runtime_arc) = self.remove_runtime(call.handle) {
            let mut runtime = lock_unpoisoned(&runtime_arc);
            runtime.fifo.take();
            let mut nydusd_record = None;
            let mut fc_record = None;
            if let Some(handle) = runtime.firecracker.take() {
                match runtime.supervisor.stop(handle, &policy) {
                    Ok(_) => {}
                    Err(error) => {
                        cleanup_error.get_or_insert(RuntimeError::from(error));
                        let _ = runtime
                            .supervisor
                            .kill(handle, config.kill_escalation.kill_grace_ms);
                    }
                }
                fc_record = Some(
                    ProcessRecord::new("firecracker", "firecracker", ProcessStateStatus::Stopped)
                        .with_identity(handle.identity)
                        .with_socket(paths.firecracker_api_socket.clone()),
                );
            }
            if let Some(handle) = runtime.nydusd.take() {
                match runtime.supervisor.stop(handle, &policy) {
                    Ok(_) => {}
                    Err(error) => {
                        cleanup_error.get_or_insert(RuntimeError::from(error));
                        let _ = runtime
                            .supervisor
                            .kill(handle, config.kill_escalation.kill_grace_ms);
                    }
                }
                nydusd_record = Some(
                    ProcessRecord::new("nydusd", "nydusd", ProcessStateStatus::Stopped)
                        .with_identity(handle.identity)
                        .with_socket(paths.vhost_socket.clone()),
                );
            }
            if let Some(record) = nydusd_record {
                records.push(record);
            }
            if let Some(record) = fc_record {
                records.push(record);
            }
        } else {
            let persisted = read_persisted_processes(paths);
            if let Err(error) = cleanup_orphan_records(
                &persisted,
                Some(config.kill_escalation.term_grace_ms),
                config.kill_escalation.kill_grace_ms,
            ) {
                cleanup_error.get_or_insert(error);
            }
            records = persisted.iter().map(stopped_from_record).collect();
        }
        if let Err(error) = cleanup_sandbox_files(paths, &media) {
            cleanup_error.get_or_insert(error);
        }
        if let Err(error) = probe_store_writer_lock(&config.store) {
            cleanup_error.get_or_insert(error);
        }
        if let Some(error) = cleanup_error {
            return Err(error);
        }
        Ok(BackendStopOutcome { processes: records })
    }

    fn kill(&self, call: &BackendCall<'_>) -> Result<BackendStopOutcome, RuntimeError> {
        let config = call.config;
        validate_backend_config(config)?;
        let paths = call.paths;
        let media = sandbox_media_paths(config);
        let kill_grace_ms = config.kill_escalation.kill_grace_ms;
        if config.mem.is_live_deferred() {
            return self.stop_or_kill_live(call, config, paths, &media);
        }
        let mut records: Vec<ProcessRecord> = Vec::new();
        let mut cleanup_error: Option<RuntimeError> = None;
        if let Some(runtime_arc) = self.remove_runtime(call.handle) {
            let mut runtime = lock_unpoisoned(&runtime_arc);
            runtime.fifo.take();
            let mut nydusd_record = None;
            let mut fc_record = None;
            if let Some(handle) = runtime.firecracker.take() {
                if let Err(error) = runtime.supervisor.kill(handle, kill_grace_ms) {
                    cleanup_error.get_or_insert(RuntimeError::from(error));
                }
                fc_record = Some(
                    ProcessRecord::new("firecracker", "firecracker", ProcessStateStatus::Stopped)
                        .with_identity(handle.identity)
                        .with_socket(paths.firecracker_api_socket.clone()),
                );
            }
            if let Some(handle) = runtime.nydusd.take() {
                if let Err(error) = runtime.supervisor.kill(handle, kill_grace_ms) {
                    cleanup_error.get_or_insert(RuntimeError::from(error));
                }
                nydusd_record = Some(
                    ProcessRecord::new("nydusd", "nydusd", ProcessStateStatus::Stopped)
                        .with_identity(handle.identity)
                        .with_socket(paths.vhost_socket.clone()),
                );
            }
            if let Some(record) = nydusd_record {
                records.push(record);
            }
            if let Some(record) = fc_record {
                records.push(record);
            }
        } else {
            let persisted = read_persisted_processes(paths);
            if let Err(error) = cleanup_orphan_records(&persisted, None, kill_grace_ms) {
                cleanup_error.get_or_insert(error);
            }
            records = persisted.iter().map(stopped_from_record).collect();
        }
        if let Err(error) = cleanup_sandbox_files(paths, &media) {
            cleanup_error.get_or_insert(error);
        }
        if let Err(error) = probe_store_writer_lock(&config.store) {
            cleanup_error.get_or_insert(error);
        }
        if let Some(error) = cleanup_error {
            return Err(error);
        }
        Ok(BackendStopOutcome { processes: records })
    }

    fn recover(
        &self,
        call: &BackendCall<'_>,
        pending: Option<&PendingCheckpointRecord>,
    ) -> Result<BackendRecoverOutcome, RuntimeError> {
        let _cow_recovery = lock_unpoisoned(&self.cow_recovery);
        let config = call.config;
        validate_backend_config(config)?;
        let paths = call.paths;
        let media = sandbox_media_paths(config);
        let parent_layers = config_parent_store_layers(config, call.parent_store_layers);
        let kill_grace_ms = config.kill_escalation.kill_grace_ms;
        if let Some(outcome) = self.adopt_cow_runtime(call, paths, pending)? {
            return Ok(outcome);
        }

        // A live runtime whose retained capture matches the pending artifact
        // is recoverable without teardown: preserve the generation (and the
        // persisted VM/guest release state) for a same-id Land retry.
        if let (Some(pending_record), Some(runtime_arc)) = (pending, self.runtime(call.handle)) {
            let live_retained = {
                let mut runtime = lock_unpoisoned(&runtime_arc);
                let matches = matches!(
                    pending_record.state,
                    PendingState::Captured | PendingState::Uncertain
                ) && runtime
                    .retained_capture
                    .as_ref()
                    .is_some_and(|capture| capture.artifact_ref() == pending_record.artifact_ref());
                if matches {
                    let (running, processes) = runtime.process_records(paths)?;
                    if running {
                        Some(processes)
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(processes) = live_retained {
                let cas = read_cas_truth(&config.store, &parent_layers, &config.branch)?;
                return Ok(BackendRecoverOutcome {
                    cas,
                    processes,
                    pending_artifact: Some(PendingArtifactState::LiveRetainedCapture),
                    recovered_state: None,
                });
            }
        }

        let mut in_memory_records: Vec<ProcessRecord> = Vec::new();
        let key = Self::key(call.handle);
        let had_runtime;
        if let Some(runtime_arc) = self.remove_runtime(call.handle) {
            had_runtime = true;
            let mut reinsert = false;
            let mut reinsert_error: Option<RuntimeError> = None;
            {
                let mut runtime = lock_unpoisoned(&runtime_arc);
                runtime.join_seed_build();
                runtime.fifo.take();
                runtime.vm_paused = false;
                runtime.parked_boundary = None;
                runtime.retained_capture.take();
                let family = runtime.family.take();
                let vhost_socket = runtime.vhost_socket.clone();
                let fc_api_socket = runtime.fc_api_socket.clone();
                let fc_extra = runtime.fc_record_extra();
                let firecracker_identity = runtime.firecracker.map(|handle| handle.identity);
                let nydusd_identity = runtime.nydusd.map(|handle| handle.identity);
                let serve_identity = runtime.serve.map(|handle| handle.identity);
                let serve_socket = runtime
                    .family_serve_socket
                    .clone()
                    .unwrap_or_else(|| serve_socket_paths(paths).0);
                if let Some(error) =
                    kill_live_runtime_processes(&mut runtime, config, kill_grace_ms)
                {
                    // Keep the family ref and all held pins while direct
                    // processes survive; retry releases them only after
                    // confirmed direct death.
                    runtime.family = family;
                    reinsert = true;
                    reinsert_error = Some(error);
                } else {
                    if let Some(identity) = nydusd_identity {
                        if runtime.nydusd.is_none() {
                            remove_child_nydusd_pin(config, identity.pid);
                        }
                    }
                    let pins = runtime.target_pins.take();
                    let mut family_serve_reaped = false;
                    match self.release_family_after_direct_death(family.as_ref(), &key, pins) {
                        FamilyPinRelease::ShutdownFailed(error) => {
                            runtime.family = family.clone();
                            reinsert = true;
                            reinsert_error = Some(error);
                        }
                        FamilyPinRelease::Shared => {
                            runtime.family = None;
                        }
                        FamilyPinRelease::FamilyStopped => {
                            family_serve_reaped = true;
                            runtime.family = None;
                        }
                        FamilyPinRelease::NoFamily => {
                            runtime.family = None;
                        }
                    }
                    if !reinsert {
                        drop(runtime.storage_seed.take());
                        let mut serve_record = serve_identity.map(|identity| {
                            ProcessRecord::new("serve", "serve", ProcessStateStatus::Stopped)
                                .with_identity(identity)
                                .with_socket(serve_socket.clone())
                        });
                        if serve_record.is_none() && family_serve_reaped {
                            if let Some(family_ref) = family.as_ref() {
                                serve_record = Some(
                                    ProcessRecord::new(
                                        "serve",
                                        "serve",
                                        ProcessStateStatus::Stopped,
                                    )
                                    .with_identity(family_ref.process_identity())
                                    .with_socket(serve_socket.clone()),
                                );
                            }
                        }
                        let nydusd_record = nydusd_identity.map(|identity| {
                            ProcessRecord::new("nydusd", "nydusd", ProcessStateStatus::Stopped)
                                .with_identity(identity)
                                .with_socket(vhost_socket)
                        });
                        let fc_record = firecracker_identity.map(|identity| {
                            ProcessRecord::new(
                                "firecracker",
                                "firecracker",
                                ProcessStateStatus::Stopped,
                            )
                            .with_identity(identity)
                            .with_socket(fc_api_socket)
                            .with_extra(fc_extra)
                        });
                        let _ = cleanup_runtime_effective_files(&runtime, config, paths, &media);
                        if let Some(record) = serve_record {
                            in_memory_records.push(record);
                        }
                        if let Some(record) = nydusd_record {
                            in_memory_records.push(record);
                        }
                        if let Some(record) = fc_record {
                            in_memory_records.push(record);
                        }
                    }
                }
            }
            if reinsert {
                self.reinsert_runtime_cell(key, runtime_arc);
                return Err(reinsert_error.expect("reinsert path retains cleanup error"));
            }
        } else {
            had_runtime = false;
        }
        self.close_pool(call.handle);
        let persisted = read_persisted_processes(paths);
        if !had_runtime {
            self.cleanup_orphans_preserving_registered_families(&persisted, kill_grace_ms)?;
            for record in &persisted {
                if record.role == "nydusd" {
                    if let Some(identity) = record.identity {
                        remove_child_nydusd_pin(config, identity.pid);
                    }
                }
            }
            self.release_family_references_for_runtime(&key)?;
        }
        self.retire_unreferenced_families()?;
        cleanup_persisted_runtime_files(&persisted, config, paths, &media)?;
        self.drop_retained_target_pins(call.handle);
        self.remove_recorded_target_pins_safe(config, &[])?;
        wait_writer_lock_free(
            &config.store,
            Duration::from_millis(kill_grace_ms.clamp(100, 5_000)),
        )?;
        self.cleanup_persisted_pool(call.handle, config)?;
        let cas = read_cas_truth(&config.store, &parent_layers, &config.branch)?;
        let processes = if had_runtime {
            in_memory_records
        } else {
            persisted.iter().map(stopped_from_record).collect()
        };
        let pending_artifact =
            pending.map(|record| classify_pending_recovery_artifact(record, &parent_layers));
        Ok(BackendRecoverOutcome {
            cas,
            processes,
            pending_artifact,
            recovered_state: None,
        })
    }
    fn checkpoint_live(
        &self,
        call: &LiveCheckpointCall<'_>,
        observer: &mut dyn LiveTransactionObserver,
    ) -> Result<BackendLiveCheckpointOutcome, RuntimeError> {
        let config = call.call.config;
        validate_backend_config(config)?;
        if !config.mem.is_live_deferred() {
            return Err(RuntimeError::NotImplemented {
                feature: "live transaction boundary requires capture=live_deferred".into(),
            });
        }
        let runtime_arc = self
            .runtime(call.call.handle)
            .ok_or_else(|| invalid("sandbox runtime state missing; create the sandbox first"))?;
        let mut runtime = lock_unpoisoned(&runtime_arc);
        if !runtime.started {
            return Err(invalid("firecracker is not started"));
        }
        run_live_checkpoint(self, &mut runtime, call, observer)
    }

    fn land_pending(
        &self,
        call: &BackendCall<'_>,
        pending: &PendingCheckpointRecord,
        force: bool,
        observer: &mut dyn LiveTransactionObserver,
    ) -> Result<BackendLiveCheckpointOutcome, RuntimeError> {
        let config = call.config;
        validate_backend_config(config)?;
        if !config.mem.is_live_deferred() {
            return Err(RuntimeError::NotImplemented {
                feature: "memory land in fs_only v1 mode (live_deferred only)".into(),
            });
        }
        if let Some(runtime_arc) = self.runtime(call.handle) {
            let mut runtime = lock_unpoisoned(&runtime_arc);
            run_land_pending(self, &mut runtime, call, pending, force, observer)
        } else {
            run_land_pending_runtime_less(call, pending, force, observer)
        }
    }

    fn restore(
        &self,
        call: &BackendCall<'_>,
        target: &CheckpointRef,
    ) -> Result<BackendRestoreOutcome, RuntimeError> {
        self.live_restore(call, target)
    }

    fn fork(
        &self,
        call: &BackendCall<'_>,
        parent: &CheckpointRef,
        children: &[ForkChildCall],
    ) -> Result<BackendForkOutcome, RuntimeError> {
        self.fork_impl(call, parent, children)
    }

    fn shutdown(&self) {
        self.shutdown_internal();
    }
}

/// Maximum Unix socket path bytes accepted by this backend (re-exported for
/// tests asserting derived-socket bounds).
pub const FC_MAX_UNIX_SOCKET_BYTES: usize = MAX_UNIX_SOCKET_PATH_BYTES;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commit::Commit;
    use std::io::Read;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct PubCase {
        dir: PathBuf,
        config: RuntimeConfigV1,
        old: Hash,
        prepared: PreparedRuntimeFs,
        manifest: Hash,
        compat: RuntimeCompat,
    }

    impl Drop for PubCase {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn hash(byte: u8) -> Hash {
        Hash([byte; 32])
    }

    fn pub_case(name: &str) -> PubCase {
        let counter = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("avfc-{name}-{}-{counter}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store_dir = dir.join("store");
        fs::create_dir_all(&store_dir).expect("create store dir");
        let old_commit = Commit::new(hash(0x01), Vec::new(), 1);
        let old = {
            let writer = ObjectStore::new_pack(&store_dir);
            writer.init_layout().expect("init layout");
            let old = writer.write_commit(&old_commit).expect("write old commit");
            writer.write_ref("main", &old).expect("write old ref");
            old
        };
        let config = crate::sandbox_runtime::parse_v1_config_value(json!({
            "sandbox_dir": dir.join("sb"),
            "store": store_dir,
            "branch": "main",
            "bootstrap": dir.join("boot.rafs"),
            "nydusd": {"binary": "/bin/sh"},
            "vmm": "firecracker",
            "mem": {
                "capture": "live_deferred",
                "land": "deferred",
                "dirty": "union",
                "prefault": "required",
                "root_guard": "swap_clean",
                "sparse": true,
                "flatten_every": 16
            },
            "socket_dir": dir.join("s"),
            "timeouts": {
                "ready_ms": 1000,
                "quiesce_ms": 1000,
                "land_ms": 1000,
                "operation_ms": 1000
            }
        }))
        .expect("valid config");
        fs::create_dir_all(&dir).expect("create test dir");
        PubCase {
            dir,
            config,
            old,
            prepared: PreparedRuntimeFs {
                tree: hash(0x11),
                expected_old: Some(old),
            },
            manifest: hash(0x22),
            compat: RuntimeCompat::new(
                "firecracker",
                "Firecracker v1.17.0-test",
                512 * 1024 * 1024,
                1,
                "{\"arch\":\"x86_64\",\"config\":{\"mem_size_mib\":512,\"vcpu_count\":1}}",
            ),
        }
    }

    impl PubCase {
        fn socket(&self) -> PathBuf {
            self.dir.join("api.sock")
        }

        fn base_commit(&self) -> Commit {
            let mut commit = Commit::new(self.prepared.tree, vec![self.old], 77);
            commit.runtime_snapshot_ref = Some(self.manifest);
            commit.runtime_compat = Some(self.compat.clone());
            commit
        }

        fn advance_cas(&self, mutate: impl FnOnce(&mut Commit)) -> Hash {
            let mut commit = self.base_commit();
            mutate(&mut commit);
            let writer = ObjectStore::new_pack(&self.config.store);
            writer.init_layout().expect("init layout");
            let hash = writer.write_commit(&commit).expect("write commit");
            writer.write_ref("main", &hash).expect("write ref");
            hash
        }
    }

    enum Reply {
        Close,
        Response { status: u16, body: String },
    }

    fn read_http_request(stream: &mut UnixStream) -> String {
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            match stream.read(&mut chunk) {
                Ok(0) => return String::new(),
                Ok(read) => {
                    raw.extend_from_slice(&chunk[..read]);
                    if let Some(position) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break position;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return String::new(),
            }
        };
        let header_text = String::from_utf8_lossy(&raw[..header_end]).into_owned();
        let mut content_length = 0usize;
        for line in header_text.lines().skip(1) {
            if let Some((name, value)) = line.split_once(':') {
                if name.trim().eq_ignore_ascii_case("content-length") {
                    content_length = value.trim().parse().unwrap_or(0);
                }
            }
        }
        let body_start = header_end + 4;
        while raw.len() < body_start + content_length {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => raw.extend_from_slice(&chunk[..read]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&raw).into_owned()
    }

    fn spawn_publish_server(socket: PathBuf, reply: Reply) -> thread::JoinHandle<String> {
        let listener = UnixListener::bind(&socket).expect("bind publish socket");
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept publish");
            let request = read_http_request(&mut stream);
            if let Reply::Response { status, body } = reply {
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
            request
        })
    }

    fn call_publish(
        case: &PubCase,
        reply: Reply,
    ) -> (Result<PublishedCheckpointHash, RuntimeError>, String) {
        let socket = case.socket();
        let _ = fs::remove_file(&socket);
        let server = spawn_publish_server(socket.clone(), reply);
        let result = publish_runtime_checkpoint(
            &case.config,
            &socket,
            &[],
            &case.prepared,
            &case.manifest,
            &case.compat,
            2_000,
        );
        let request = server.join().expect("server joins");
        (result, request)
    }

    #[test]
    fn publish_reconciles_exact_cas_on_lost_malformed_and_non_200_responses() {
        for (name, reply_kind) in [
            ("lost", 0u8),
            ("malformed", 1u8),
            ("malformed-hex", 2u8),
            ("status400", 3u8),
            ("valid200", 4u8),
        ] {
            let case = pub_case(&format!("ok-{name}"));
            let commit = case.advance_cas(|_| {});
            let reply = match reply_kind {
                0 => Reply::Close,
                1 => Reply::Response {
                    status: 200,
                    body: "{\"root\":".into(),
                },
                2 => Reply::Response {
                    status: 200,
                    body: "{\"commit\":\"not-a-hash\",\"root\":\"also-not\"}".into(),
                },
                3 => Reply::Response {
                    status: 400,
                    body: "{\"error\":\"conflict\"}".into(),
                },
                _ => Reply::Response {
                    status: 200,
                    body: json!({
                        "commit": hash_to_hex(&commit),
                        "root": hash_to_hex(&case.prepared.tree),
                    })
                    .to_string(),
                },
            };
            let (result, request) = call_publish(&case, reply);
            let published = result.unwrap_or_else(|error| panic!("{name}: {error:?}"));
            assert_eq!(published.commit, commit, "{name}");
            assert_eq!(published.tree, case.prepared.tree, "{name}");
            assert!(
                request.starts_with("POST /api/v2/agentvfs/runtime/publish "),
                "{request}"
            );
            let body = request
                .split_once("\r\n\r\n")
                .map(|(_, body)| body)
                .expect("request body");
            let parsed: Value = serde_json::from_str(body).expect("request body json");
            assert_eq!(parsed["tree"], json!(hash_to_hex(&case.prepared.tree)));
            assert_eq!(parsed["expected_old"], json!(hash_to_hex(&case.old)));
            assert_eq!(parsed["manifest"], json!(hash_to_hex(&case.manifest)));
            assert_eq!(parsed["vmm"], json!("firecracker"));
            assert_eq!(parsed["vmm_version"], json!(case.compat.vmm_version));
            assert_eq!(parsed["mem_bytes"], json!(case.compat.mem_bytes));
            assert_eq!(parsed["vcpus"], json!(case.compat.vcpus));
            assert_eq!(parsed["machine"], json!(case.compat.machine));
        }
    }

    #[test]
    fn publish_rejects_valid_200_commit_or_root_disagreeing_with_cas() {
        // Valid 200 whose commit differs from the exact CAS head.
        let case = pub_case("head-mismatch");
        let commit = case.advance_cas(|_| {});
        let other = hash(0xab);
        assert_ne!(other, commit);
        let (result, _) = call_publish(
            &case,
            Reply::Response {
                status: 200,
                body: json!({
                    "commit": hash_to_hex(&other),
                    "root": hash_to_hex(&case.prepared.tree),
                })
                .to_string(),
            },
        );
        assert!(
            result.is_err(),
            "commit/CAS head mismatch must fail: {result:?}"
        );

        // Valid 200 whose root differs from the prepared tree, even with
        // exact CAS truth present.
        let case = pub_case("root-mismatch");
        let _commit = case.advance_cas(|_| {});
        let (result, _) = call_publish(
            &case,
            Reply::Response {
                status: 200,
                body: json!({
                    "commit": hash_to_hex(&hash(0xcd)),
                    "root": hash_to_hex(&hash(0x33)),
                })
                .to_string(),
            },
        );
        assert!(result.is_err(), "root/tree mismatch must fail: {result:?}");
    }

    #[test]
    fn publish_never_accepts_no_cas_or_wrong_parent_tree_manifest_compat() {
        enum Mismatch {
            NoCas,
            Parent,
            Tree,
            Manifest,
            Compat,
        }
        let variants = [
            ("no-cas", Mismatch::NoCas),
            ("parent", Mismatch::Parent),
            ("tree", Mismatch::Tree),
            ("manifest", Mismatch::Manifest),
            ("compat", Mismatch::Compat),
        ];
        for (label, mismatch) in variants {
            let replies_for = |commit_hex: &str, tree_hex: &str| -> Vec<(String, Reply)> {
                vec![
                    ("lost".into(), Reply::Close),
                    (
                        "malformed".into(),
                        Reply::Response {
                            status: 200,
                            body: "{\"root\":".into(),
                        },
                    ),
                    (
                        "status400".into(),
                        Reply::Response {
                            status: 400,
                            body: "{\"error\":\"conflict\"}".into(),
                        },
                    ),
                    (
                        "valid200".into(),
                        Reply::Response {
                            status: 200,
                            body: json!({"commit": commit_hex, "root": tree_hex}).to_string(),
                        },
                    ),
                ]
            };
            match mismatch {
                Mismatch::NoCas => {
                    let case = pub_case(&format!("m-{label}"));
                    let replies =
                        replies_for(&hash_to_hex(&hash(0xab)), &hash_to_hex(&case.prepared.tree));
                    for (reply_label, reply) in replies {
                        let (result, _) = call_publish(&case, reply);
                        assert!(
                            result.is_err(),
                            "{label}/{reply_label} with no CAS must fail: {result:?}"
                        );
                    }
                    continue;
                }
                Mismatch::Parent => {
                    let case = pub_case(&format!("m-{label}"));
                    let commit = case.advance_cas(|commit| {
                        commit.parents = vec![hash(0x99)];
                    });
                    let replies =
                        replies_for(&hash_to_hex(&commit), &hash_to_hex(&case.prepared.tree));
                    for (reply_label, reply) in replies {
                        let (result, _) = call_publish(&case, reply);
                        assert!(
                            result.is_err(),
                            "parent mismatch ({reply_label}) must never be accepted: {result:?}"
                        );
                    }
                    continue;
                }
                Mismatch::Tree => {
                    let case = pub_case(&format!("m-{label}"));
                    let commit = case.advance_cas(|commit| commit.tree = hash(0x44));
                    let replies =
                        replies_for(&hash_to_hex(&commit), &hash_to_hex(&case.prepared.tree));
                    for (reply_label, reply) in replies {
                        let (result, _) = call_publish(&case, reply);
                        assert!(
                            result.is_err(),
                            "tree mismatch ({reply_label}) must fail: {result:?}"
                        );
                    }
                    continue;
                }
                Mismatch::Manifest => {
                    let case = pub_case(&format!("m-{label}"));
                    let commit = case.advance_cas(|commit| {
                        commit.runtime_snapshot_ref = Some(hash(0x55));
                    });
                    let replies =
                        replies_for(&hash_to_hex(&commit), &hash_to_hex(&case.prepared.tree));
                    for (reply_label, reply) in replies {
                        let (result, _) = call_publish(&case, reply);
                        assert!(
                            result.is_err(),
                            "manifest mismatch ({reply_label}) must fail: {result:?}"
                        );
                    }
                    continue;
                }
                Mismatch::Compat => {
                    let case = pub_case(&format!("m-{label}"));
                    let commit = case.advance_cas(|commit| {
                        commit.runtime_compat = Some(RuntimeCompat::new(
                            "firecracker",
                            "Firecracker v0.0.0-other",
                            512 * 1024 * 1024,
                            1,
                            "{\"arch\":\"x86_64\",\"config\":{\"mem_size_mib\":512,\"vcpu_count\":1}}",
                        ));
                    });
                    let replies =
                        replies_for(&hash_to_hex(&commit), &hash_to_hex(&case.prepared.tree));
                    for (reply_label, reply) in replies {
                        let (result, _) = call_publish(&case, reply);
                        assert!(
                            result.is_err(),
                            "compat mismatch ({reply_label}) must fail: {result:?}"
                        );
                    }
                    continue;
                }
            }
        }
    }

    fn helper_temp_dir(name: &str) -> PathBuf {
        let counter = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("avt-{name}-{}-{counter}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create helper dir");
        dir
    }

    fn helper_live_config(dir: &Path, quiesce_ms: u64) -> RuntimeConfigV1 {
        crate::sandbox_runtime::parse_v1_config_value(json!({
            "sandbox_dir": dir.join("sb"),
            "store": dir.join("store"),
            "branch": "main",
            "bootstrap": dir.join("boot.rafs"),
            "nydusd": {"binary": "/bin/sh"},
            "vmm": "firecracker",
            "mem": {
                "capture": "live_deferred",
                "land": "deferred",
                "dirty": "union",
                "prefault": "required",
                "root_guard": "swap_clean",
                "sparse": true,
                "flatten_every": 16
            },
            "socket_dir": dir.join("s"),
            "timeouts": {
                "ready_ms": 1000,
                "quiesce_ms": quiesce_ms,
                "land_ms": 1000,
                "operation_ms": 1000
            },
            "kill_escalation": {
                "term_grace_ms": 100,
                "kill_grace_ms": 300
            }
        }))
        .expect("helper config valid")
    }

    #[derive(Default)]
    struct RecordingObserver {
        updates: Vec<PendingCheckpointRecord>,
        dirty_fetch: Option<FetchState>,
        resume_fence: Option<bool>,
    }

    impl LiveTransactionObserver for RecordingObserver {
        fn pending_updated(
            &mut self,
            record: &PendingCheckpointRecord,
        ) -> Result<(), RuntimeError> {
            self.updates.push(record.clone());
            Ok(())
        }

        fn pending_cleared(&mut self) -> Result<(), RuntimeError> {
            Ok(())
        }

        fn dirty_fetch_updated(&mut self, state: FetchState) {
            self.dirty_fetch = Some(state);
        }

        fn resume_fence(&mut self, resumed: bool) {
            self.resume_fence = Some(resumed);
        }
    }

    struct PATCHStub {
        stop: Arc<std::sync::atomic::AtomicBool>,
        thread: Option<thread::JoinHandle<()>>,
        fail_resume: Arc<std::sync::atomic::AtomicU32>,
        path: PathBuf,
    }

    impl PATCHStub {
        fn start(path: &Path, events: Arc<Mutex<Vec<String>>>) -> Self {
            let _ = fs::remove_file(path);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("create stub socket parent");
            }
            let listener = UnixListener::bind(path).expect("bind stub fc socket");
            listener.set_nonblocking(true).expect("stub nonblocking");
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let thread_stop = Arc::clone(&stop);
            let fail_resume = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let thread_fail = Arc::clone(&fail_resume);
            let thread = thread::spawn(move || {
                while !thread_stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let mut raw = Vec::new();
                            let mut buffer = [0u8; 4096];
                            let header_end = loop {
                                match stream.read(&mut buffer) {
                                    Ok(0) => break None,
                                    Ok(read) => {
                                        raw.extend_from_slice(&buffer[..read]);
                                        if let Some(position) =
                                            raw.windows(4).position(|w| w == b"\r\n\r\n")
                                        {
                                            break Some(position);
                                        }
                                    }
                                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                                        continue
                                    }
                                    Err(_) => break None,
                                }
                            };
                            let Some(header_end) = header_end else {
                                continue;
                            };
                            let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
                            let mut content_length = 0usize;
                            for line in head.lines().skip(1) {
                                if let Some((name, value)) = line.split_once(':') {
                                    if name.trim().eq_ignore_ascii_case("content-length") {
                                        content_length = value.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                            while raw.len() < header_end + 4 + content_length {
                                match stream.read(&mut buffer) {
                                    Ok(0) => break,
                                    Ok(read) => raw.extend_from_slice(&buffer[..read]),
                                    Err(_) => break,
                                }
                            }
                            let body = String::from_utf8_lossy(&raw[header_end + 4..]).into_owned();
                            let request_line = head.lines().next().unwrap_or("").to_string();
                            if request_line.starts_with("PATCH /vm") && body.contains("\"Paused\"")
                            {
                                events.lock().unwrap().push("PATCH Paused".into());
                                let _ = stream.write_all(
                                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                            } else if request_line.starts_with("PATCH /vm")
                                && body.contains("\"Resumed\"")
                            {
                                let events_for_resume = events.lock().unwrap().len();
                                let _ = events_for_resume;
                                let failure = thread_fail.load(Ordering::SeqCst) > 0;
                                if failure {
                                    thread_fail.fetch_sub(1, Ordering::SeqCst);
                                    events.lock().unwrap().push("PATCH Resumed fail".into());
                                    let _ = stream.write_all(
                                        b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                    );
                                } else {
                                    events.lock().unwrap().push("PATCH Resumed".into());
                                    let _ = stream.write_all(
                                        b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                    );
                                }
                            } else {
                                let _ = stream.write_all(
                                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                            }
                            let _ = stream.flush();
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                stop,
                thread: Some(thread),
                fail_resume,
                path: path.to_path_buf(),
            }
        }
    }

    impl Drop for PATCHStub {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
            let _ = fs::remove_file(&self.path);
        }
    }

    struct GuestFifoThread {
        stop: Arc<std::sync::atomic::AtomicBool>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl GuestFifoThread {
        fn start(
            fifo: &Path,
            guest_log: &Path,
            events: Arc<Mutex<Vec<String>>>,
            ack: bool,
        ) -> Self {
            let fifo_path = fifo.to_path_buf();
            let guest_log = guest_log.to_path_buf();
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let thread_stop = Arc::clone(&stop);
            let thread = thread::spawn(move || {
                let mut file = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&fifo_path)
                    .expect("open helper fifo read");
                let mut pending = Vec::new();
                let mut chunk = [0u8; 512];
                while !thread_stop.load(Ordering::SeqCst) {
                    match file.read(&mut chunk) {
                        Ok(0) => std::thread::sleep(Duration::from_millis(5)),
                        Ok(read) => {
                            pending.extend_from_slice(&chunk[..read]);
                            while let Some(position) =
                                pending.iter().position(|&byte| byte == b'\n')
                            {
                                let line: Vec<u8> = pending.drain(..=position).collect();
                                let text = String::from_utf8_lossy(&line[..line.len() - 1])
                                    .trim()
                                    .to_string();
                                let Some(seq) = text
                                    .strip_prefix("GO ")
                                    .and_then(|rest| rest.split_whitespace().next())
                                    .and_then(|seq| seq.parse::<u64>().ok())
                                else {
                                    continue;
                                };
                                events.lock().unwrap().push(format!("GO {seq}"));
                                if ack {
                                    let mut log = OpenOptions::new()
                                        .append(true)
                                        .open(&guest_log)
                                        .expect("append guest ack");
                                    writeln!(log, "GO_ACK seq={seq} lin=test")
                                        .expect("write guest ack");
                                }
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                stop,
                thread: Some(thread),
            }
        }
    }

    impl Drop for GuestFifoThread {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn helper_runtime(
        dir: &Path,
        config: &RuntimeConfigV1,
    ) -> (SandboxRuntime, SandboxPaths, SandboxMediaPaths) {
        let media = sandbox_media_paths(config);
        fs::create_dir_all(&config.sandbox_dir).expect("create helper sandbox dir");
        fs::create_dir_all(&config.socket_dir).expect("create helper socket dir");
        fs::create_dir_all(dir.join("state")).expect("create helper state dir");
        fs::write(&media.guest_log, b"FC1_GUEST_READY\n").expect("write helper guest log");
        ensure_fifo(&media.fifo).expect("create helper fifo");
        let paths = derive_sandbox_paths(config, &dir.join("state")).expect("derive paths");
        let mut runtime = SandboxRuntime::new(
            media.guest_log.clone(),
            paths.vhost_socket.clone(),
            paths.firecracker_api_socket.clone(),
            media.firecracker_log.clone(),
            media.fifo.clone(),
        );
        runtime.guest_reader.reset_path(media.guest_log.clone());
        runtime.guest_reader.skip_to_end();
        let spec = ProcessSpec::new("/bin/sleep")
            .arg("30")
            .stdin(StdioSpec::Null)
            .stdout(StdioSpec::Null)
            .stderr(StdioSpec::Null);
        let handle = runtime.supervisor.spawn(&spec).expect("spawn helper vmm");
        runtime.firecracker = Some(handle);
        runtime.started = true;
        runtime.fifo = Some(open_fifo_nonblocking(&media.fifo).expect("open helper fifo"));
        (runtime, paths, media)
    }

    fn helper_pending_record(
        config: &RuntimeConfigV1,
        quiesce: GuestQuiesce,
        state: PendingState,
        vm_paused: bool,
        vm_resumed: bool,
        guest_released: bool,
    ) -> PendingCheckpointRecord {
        PendingCheckpointRecord {
            operation_id: crate::sandbox_runtime::OperationId::new("op-helper").unwrap(),
            is_root: true,
            tree: hash(0x10),
            expected_old: Some(hash(0x01)),
            manifest: hash(0x22),
            manifest_depth: 0,
            shape: PendingManifestShape::RootDense,
            mem_size: 4096,
            tail_hash: hash(0x33),
            vmstate: config.sandbox_dir.join("vmstate-helper.bin"),
            store: config.store.clone(),
            dirty_parent: None,
            dirty_fetch: FetchState::Issued,
            state,
            vm_paused,
            resumed_at_ns: None,
            blocked_subsequent_boundaries: false,
            capture_retained: false,
            quiesce: Some(guest_quiesce_to_pending(quiesce)),
            vm_resumed,
            guest_released,
            detail: None,
        }
    }

    #[test]
    fn fence_land_release_drain_orders_resume_before_go_and_ack() {
        let dir = helper_temp_dir("fence-drain");
        let config = helper_live_config(&dir, 400);
        let (mut runtime, paths, media) = helper_runtime(&dir, &config);
        let events = Arc::new(Mutex::new(Vec::new()));
        let stub = PATCHStub::start(&paths.firecracker_api_socket, Arc::clone(&events));
        let _guest =
            GuestFifoThread::start(&media.fifo, &media.guest_log, Arc::clone(&events), true);
        runtime.vm_paused = true;
        let mut record = helper_pending_record(
            &config,
            GuestQuiesce::Drain { seq: 700_000_001 },
            PendingState::Uncertain,
            true,
            false,
            false,
        );
        let mut observer = RecordingObserver::default();
        let mut progress = LiveTxProgress::new();
        progress.pending = Some(record.clone());
        fence_land_release(
            &mut runtime,
            &config,
            &paths,
            &media,
            &mut record,
            &mut observer,
            &mut progress,
        )
        .expect("fence succeeds");
        assert_eq!(
            events.lock().unwrap().clone(),
            vec!["PATCH Resumed".to_string(), "GO 700000001".to_string()]
        );
        assert!(!record.vm_paused);
        assert!(record.vm_resumed);
        assert!(record.guest_released);
        assert!(!runtime.vm_paused);
        assert_eq!(observer.updates.len(), 2);
        assert_eq!(observer.updates[0].vm_paused, true);
        assert_eq!(observer.updates[0].vm_resumed, true);
        assert_eq!(observer.updates[0].guest_released, false);
        assert_eq!(observer.updates[1].vm_paused, false);
        assert_eq!(observer.updates[1].guest_released, true);
        drop(stub);
        drop(runtime);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fence_land_release_parked_go_resumes_without_go_and_skips_released() {
        let dir = helper_temp_dir("fence-parked");
        let config = helper_live_config(&dir, 400);
        let (mut runtime, paths, media) = helper_runtime(&dir, &config);
        let events = Arc::new(Mutex::new(Vec::new()));
        let _stub = PATCHStub::start(&paths.firecracker_api_socket, Arc::clone(&events));
        let _guest =
            GuestFifoThread::start(&media.fifo, &media.guest_log, Arc::clone(&events), true);
        runtime.vm_paused = true;
        let mut record = helper_pending_record(
            &config,
            GuestQuiesce::ParkedGo { seq: 41 },
            PendingState::Uncertain,
            true,
            false,
            false,
        );
        let mut observer = RecordingObserver::default();
        let mut progress = LiveTxProgress::new();
        progress.pending = Some(record.clone());
        fence_land_release(
            &mut runtime,
            &config,
            &paths,
            &media,
            &mut record,
            &mut observer,
            &mut progress,
        )
        .expect("parked fence succeeds");
        assert_eq!(
            events.lock().unwrap().clone(),
            vec!["PATCH Resumed".to_string()]
        );
        assert!(!record.vm_paused);
        assert!(record.vm_resumed);
        assert!(record.guest_released);
        // Already released records skip the fence entirely.
        events.lock().unwrap().clear();
        let before_updates = observer.updates.len();
        fence_land_release(
            &mut runtime,
            &config,
            &paths,
            &media,
            &mut record,
            &mut observer,
            &mut progress,
        )
        .expect("released fence skips");
        assert!(events.lock().unwrap().is_empty());
        assert_eq!(observer.updates.len(), before_updates);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fence_land_release_failures_tear_down_and_keep_flags_conservative() {
        // Resume HTTP failure.
        let dir = helper_temp_dir("fence-resume-fail");
        let config = helper_live_config(&dir, 200);
        let (mut runtime, paths, media) = helper_runtime(&dir, &config);
        let events = Arc::new(Mutex::new(Vec::new()));
        let stub = PATCHStub::start(&paths.firecracker_api_socket, Arc::clone(&events));
        stub.fail_resume.store(1, Ordering::SeqCst);
        let _guest =
            GuestFifoThread::start(&media.fifo, &media.guest_log, Arc::clone(&events), true);
        runtime.vm_paused = true;
        let mut record = helper_pending_record(
            &config,
            GuestQuiesce::Drain { seq: 700_000_001 },
            PendingState::Captured,
            true,
            false,
            false,
        );
        let mut observer = RecordingObserver::default();
        let mut progress = LiveTxProgress::new();
        progress.pending = Some(record.clone());
        let error = fence_land_release(
            &mut runtime,
            &config,
            &paths,
            &media,
            &mut record,
            &mut observer,
            &mut progress,
        )
        .expect_err("resume failure must fail fence");
        assert!(
            matches!(error, RuntimeError::InvalidRequest { .. }),
            "{error:?}"
        );
        assert!(record.vm_paused);
        assert!(!record.vm_resumed);
        assert!(!record.guest_released);
        assert_eq!(observer.resume_fence, Some(false));
        assert_eq!(
            events.lock().unwrap().clone(),
            vec!["PATCH Resumed fail".to_string()]
        );
        assert!(runtime.firecracker.is_none() || runtime.nydusd.is_none());
        drop(stub);
        drop(runtime);
        let _ = fs::remove_dir_all(&dir);

        // Resume succeeds but GO never acknowledges: tear down, keep guest
        // unreleased and vm_paused conservative.
        let dir = helper_temp_dir("fence-go-fail");
        let config = helper_live_config(&dir, 150);
        let (mut runtime, paths, media) = helper_runtime(&dir, &config);
        let events = Arc::new(Mutex::new(Vec::new()));
        let stub = PATCHStub::start(&paths.firecracker_api_socket, Arc::clone(&events));
        let _guest =
            GuestFifoThread::start(&media.fifo, &media.guest_log, Arc::clone(&events), false);
        runtime.vm_paused = true;
        let mut record = helper_pending_record(
            &config,
            GuestQuiesce::Drain { seq: 700_000_001 },
            PendingState::Uncertain,
            true,
            false,
            false,
        );
        let mut observer = RecordingObserver::default();
        let mut progress = LiveTxProgress::new();
        progress.pending = Some(record.clone());
        let error = fence_land_release(
            &mut runtime,
            &config,
            &paths,
            &media,
            &mut record,
            &mut observer,
            &mut progress,
        )
        .expect_err("GO failure must fail fence");
        assert!(
            matches!(error, RuntimeError::GuestQuiesceFailed { .. }),
            "{error:?}"
        );
        assert!(record.vm_paused);
        assert!(record.vm_resumed);
        assert!(!record.guest_released);
        assert_eq!(observer.resume_fence, Some(false));
        assert_eq!(
            events.lock().unwrap().clone(),
            vec!["PATCH Resumed".to_string(), "GO 700000001".to_string()]
        );
        drop(stub);
        drop(runtime);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parked_boundary_detection_is_fresh_consumed_and_vm_bound() {
        let dir = helper_temp_dir("parked-detect");
        let config = helper_live_config(&dir, 200);
        let (mut runtime, _paths, media) = helper_runtime(&dir, &config);
        let op_a = crate::sandbox_runtime::OperationId::new("op-a").unwrap();
        let op_b = crate::sandbox_runtime::OperationId::new("op-b").unwrap();
        let append = |text: &str| {
            let mut file = OpenOptions::new()
                .append(true)
                .open(&media.guest_log)
                .unwrap();
            write!(file, "{text}\n").unwrap();
        };
        append("PARK 41");
        append("ATVERB 41 checkpoint {\"seq\": 41, \"verb\": \"checkpoint\"}");
        let detected = detect_fresh_parked_boundary(&mut runtime, &op_a)
            .unwrap()
            .expect("fresh ATVERB detected");
        assert_eq!(detected, GuestQuiesce::ParkedGo { seq: 41 });
        let boundary = runtime.parked_boundary.clone().expect("boundary claimed");
        assert_eq!(boundary.seq, 41);
        assert_eq!(
            boundary.log_end_offset,
            fs::metadata(&media.guest_log).unwrap().len()
        );
        assert_eq!(boundary.operation_id, op_a);
        // Host Firecracker logger lines share guest.log but are not guest
        // output, so a same-operation retry may still reuse the boundary.
        append("2026-12-17T00:00:00Z [agentvfs-fc-test:main] host log");
        assert_eq!(
            detect_fresh_parked_boundary(&mut runtime, &op_a).unwrap(),
            Some(GuestQuiesce::ParkedGo { seq: 41 })
        );
        // A consumed/released boundary is never reused even with no new output
        // and even for the same operation id.
        runtime.mark_parked_boundary_used(41);
        assert_eq!(
            detect_fresh_parked_boundary(&mut runtime, &op_a).unwrap(),
            None
        );
        assert_eq!(
            detect_fresh_parked_boundary(&mut runtime, &op_b).unwrap(),
            None
        );
        // New non-ATVERB output does not turn anything historical into parked.
        append("STEP {\"idx\": 1}");
        assert_eq!(
            detect_fresh_parked_boundary(&mut runtime, &op_b).unwrap(),
            None
        );
        // Even a re-printed/reused consumed sequence at a new offset is rejected.
        append("ATVERB 41 checkpoint {\"seq\": 41, \"verb\": \"checkpoint\"}");
        assert_eq!(
            detect_fresh_parked_boundary(&mut runtime, &op_b).unwrap(),
            None
        );
        // A fresh ATVERB at a new offset is accepted, then a different
        // operation may not reinterpret that still-claimed boundary.
        append("ATVERB 42 checkpoint {\"seq\": 42, \"verb\": \"checkpoint\"}");
        assert_eq!(
            detect_fresh_parked_boundary(&mut runtime, &op_b).unwrap(),
            Some(GuestQuiesce::ParkedGo { seq: 42 })
        );
        assert_eq!(
            detect_fresh_parked_boundary(&mut runtime, &op_a).unwrap(),
            None
        );
        drop(runtime);
        let _ = fs::remove_dir_all(&dir);
    }

    struct DrainAckFifo {
        stop: Arc<std::sync::atomic::AtomicBool>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl DrainAckFifo {
        fn start(fifo: &Path, guest_log: &Path) -> Self {
            let fifo_path = fifo.to_path_buf();
            let guest_log = guest_log.to_path_buf();
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let thread_stop = Arc::clone(&stop);
            let thread = thread::spawn(move || {
                let mut file = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&fifo_path)
                    .expect("open drain fifo");
                let mut pending = Vec::new();
                let mut chunk = [0u8; 512];
                while !thread_stop.load(Ordering::SeqCst) {
                    match file.read(&mut chunk) {
                        Ok(0) => std::thread::sleep(Duration::from_millis(5)),
                        Ok(read) => {
                            pending.extend_from_slice(&chunk[..read]);
                            while let Some(position) =
                                pending.iter().position(|&byte| byte == b'\n')
                            {
                                let line: Vec<u8> = pending.drain(..=position).collect();
                                let text = String::from_utf8_lossy(&line[..line.len() - 1])
                                    .trim()
                                    .to_string();
                                if let Some(seq) = text
                                    .strip_prefix("DRAIN ")
                                    .map(str::trim)
                                    .filter(|seq| !seq.is_empty())
                                {
                                    let mut log = OpenOptions::new()
                                        .append(true)
                                        .open(&guest_log)
                                        .expect("append drain ack");
                                    writeln!(log, "RBDRAIN_SYNCED seq={seq} n=1")
                                        .expect("write drain ack");
                                }
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                stop,
                thread: Some(thread),
            }
        }
    }

    impl Drop for DrainAckFifo {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    #[test]
    fn claimed_seq_reprint_forces_drain_for_same_and_different_op() {
        for (label, first_op_name, second_op_name, seq) in [
            ("same-op", "op-a", "op-a", 41u64),
            ("different-op", "op-a", "op-b", 51u64),
        ] {
            let dir = helper_temp_dir(&format!("parked-reprint-{label}"));
            let config = helper_live_config(&dir, 400);
            let (mut runtime, _paths, media) = helper_runtime(&dir, &config);
            let first_op = crate::sandbox_runtime::OperationId::new(first_op_name).unwrap();
            let second_op = crate::sandbox_runtime::OperationId::new(second_op_name).unwrap();
            let append = |text: &str| {
                let mut file = OpenOptions::new()
                    .append(true)
                    .open(&media.guest_log)
                    .unwrap();
                write!(file, "{text}\n").unwrap();
            };
            append(&format!("PARK {seq}"));
            append(&format!(
                "ATVERB {seq} checkpoint {{\"seq\": {seq}, \"verb\": \"checkpoint\"}}"
            ));
            // Claim seq N without consuming it.
            assert_eq!(
                quiesce_guest_before_checkpoint(&mut runtime, &config, &first_op).unwrap(),
                GuestQuiesce::ParkedGo { seq },
                "{label}"
            );
            let boundary = runtime.parked_boundary.clone().expect("claimed boundary");
            assert!(!boundary.consumed && !boundary.released, "{label}");
            // Guest output advances, then the same sequence is reprinted at a
            // later offset without the boundary ever being consumed.
            append("STEP {\"idx\": 1}");
            append(&format!(
                "ATVERB {seq} checkpoint {{\"seq\": {seq}, \"verb\": \"checkpoint\"}}"
            ));
            assert!(
                fs::metadata(&media.guest_log).unwrap().len() > boundary.log_end_offset,
                "{label}"
            );
            let _drain_ack = DrainAckFifo::start(&media.fifo, &media.guest_log);
            // Neither same-op nor different-op may treat the reprint as a
            // parked boundary; quiesce must fall through to DRAIN/ack.
            let quiesce =
                quiesce_guest_before_checkpoint(&mut runtime, &config, &second_op).unwrap();
            assert_eq!(
                quiesce,
                GuestQuiesce::Drain { seq: 700_000_001 },
                "{label}: claimed seq reprint bypassed DRAIN"
            );
            let guest_log = fs::read_to_string(&media.guest_log).unwrap_or_default();
            assert!(
                guest_log.contains("RBDRAIN_SYNCED seq=700000001"),
                "{label}: DRAIN ack missing: {guest_log}"
            );
            assert!(
                runtime.parked_boundary.is_none(),
                "{label}: rejected reprint must not stay claimed"
            );
            drop(runtime);
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn recovery_artifact_classifier_uses_store_truth() {
        let dir = helper_temp_dir("recover-classify");
        let config = helper_live_config(&dir, 200);
        let mut record = helper_pending_record(
            &config,
            GuestQuiesce::Drain { seq: 700_000_001 },
            PendingState::Captured,
            false,
            true,
            true,
        );
        assert_eq!(
            classify_pending_recovery_artifact(&record, &[]),
            PendingArtifactState::MissingArtifact
        );
        record.state = PendingState::Lost;
        assert_eq!(
            classify_pending_recovery_artifact(&record, &[]),
            PendingArtifactState::Lost
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn test_pin_live_locked(path: &Path) -> bool {
        let Ok(file) = OpenOptions::new().read(true).write(true).open(path) else {
            return false;
        };
        matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
    }

    #[test]
    fn incomplete_target_pin_owner_temp_is_removed_but_malformed_and_unknown_fail_closed() {
        let dir = helper_temp_dir("pin-owner-temp");
        let config = helper_live_config(&dir, 200);
        let owner_dir = config.sandbox_dir.join(TARGET_PIN_OWNER_DIR);
        fs::create_dir_all(&owner_dir).expect("create owner dir");
        let temp = owner_dir.join("runtime-restore-999999-1.tmp.999999");
        fs::write(&temp, b"{\"format\":1").expect("write truncated temp");
        remove_recorded_target_pins_except(&config, &[]).expect("recognized temp is recoverable");
        assert!(!temp.exists());
        assert!(!owner_dir.exists());

        fs::create_dir_all(&owner_dir).expect("recreate owner dir");
        let malformed = owner_dir.join("runtime-restore-999999-2.json");
        fs::write(&malformed, b"{\"format\":1").expect("write truncated finalized record");
        let error = remove_recorded_target_pins_except(&config, &[])
            .expect_err("malformed finalized record must fail closed");
        let text = error.to_string();
        assert!(
            text.contains("invalid target pin owner record"),
            "unexpected malformed error: {text}"
        );
        assert!(malformed.is_file());
        fs::remove_file(&malformed).expect("remove malformed");

        let unknown = owner_dir.join("notes.txt");
        fs::write(&unknown, b"foreign").expect("write unknown entry");
        let error = remove_recorded_target_pins_except(&config, &[])
            .expect_err("unknown target-pin owner entry must fail closed");
        assert!(
            error
                .to_string()
                .contains("unrecognized target pin owner entry"),
            "unexpected unknown-entry error: {error}"
        );
        assert!(unknown.is_file());
        fs::remove_file(&unknown).expect("remove unknown");

        let bad_temp = owner_dir.join("runtime-fork-1-1.tmp.notapid");
        fs::write(&bad_temp, b"foreign").expect("write non-pid temp entry");
        let error = remove_recorded_target_pins_except(&config, &[])
            .expect_err("non-pid temp name must not be treated as our atomic temp");
        assert!(
            error
                .to_string()
                .contains("unrecognized target pin owner entry"),
            "unexpected bad-temp error: {error}"
        );
        fs::remove_file(&bad_temp).expect("remove bad temp");

        let mismatched = owner_dir.join("runtime-fork-9-9.json");
        let record = TargetPinOwnerRecord {
            format: TARGET_PIN_OWNER_FORMAT,
            id: "runtime-fork-1-1".into(),
            pin_paths: Vec::new(),
            target_commit: hash_to_hex(&hash(0x10)),
            target_manifest: hash_to_hex(&hash(0x11)),
            layers: Vec::new(),
        };
        fs::write(
            &mismatched,
            serde_json::to_vec(&record).expect("serialize mismatched record"),
        )
        .expect("write mismatched record");
        let error = remove_recorded_target_pins_except(&config, &[])
            .expect_err("record id/filename mismatch must fail closed");
        assert!(
            error.to_string().contains("does not match filename"),
            "unexpected mismatch error: {error}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn kill_timeout_retains_live_pins_sidecar_and_gc_refusal_until_retry_clears() {
        let dir = helper_temp_dir("kill-timeout-pins");
        let config = helper_live_config(&dir, 200);
        fs::create_dir_all(&config.store).expect("create store dir");
        let writer = ObjectStore::new_pack(&config.store);
        writer.init_layout().expect("init store layout");
        let base_tree = writer
            .write_tree(&crate::tree_serialize::serialize_tree_v1(&[]))
            .expect("write base tree");
        let base = writer
            .write_commit(&Commit::new(base_tree, Vec::new(), 1))
            .expect("write base commit");
        writer.write_ref("main", &base).expect("write main ref");
        let target_tree = writer
            .write_tree(&crate::tree_serialize::serialize_tree_v2(&[]))
            .expect("write target tree");
        let target = writer
            .write_commit(&Commit::new(target_tree, vec![base], 2))
            .expect("write target commit");
        drop(writer);

        let manifest = hash(0x22);
        let pins = LifetimeTargetPins::acquire(&config, &[], "restore", target, manifest)
            .expect("acquire lifetime pins");
        let owner_path = pins.owner_path().to_path_buf();
        let owner_dir = owner_path.parent().expect("owner dir").to_path_buf();
        let pin_files: Vec<PathBuf> = fs::read_dir(config.store.join(PINS_DIR))
            .expect("read pins dir")
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("runtime-"))
            })
            .collect();
        assert_eq!(pin_files.len(), 1, "expected one runtime pin file");
        assert!(test_pin_live_locked(&pin_files[0]));

        let (mut runtime, paths, media) = helper_runtime(&dir, &config);
        runtime.target_pins = Some(pins);
        let sandbox = SandboxHandle {
            sandbox_id: crate::sandbox_runtime::SandboxId::new("sb-kill-timeout").unwrap(),
            generation: 1,
        };
        let fc_identity = runtime
            .firecracker
            .expect("helper firecracker handle")
            .identity;
        let backend = FirecrackerBackend::new();
        backend.insert_runtime(&sandbox, runtime);
        let op_id = crate::sandbox_runtime::OperationId::new("kill-timeout").unwrap();
        let call = BackendCall {
            op_id: &op_id,
            handle: &sandbox,
            config: &config,
            paths: &paths,
            last_published: None,
            committed_checkpoints: &[],
            parent_store_layers: &[],
        };

        FORCE_LIVE_KILL_TIMEOUT.with(|flag| flag.set(true));
        let error = backend
            .stop_or_kill_live(&call, &config, &paths, &media)
            .expect_err("kill timeout must fail the stop");
        assert!(
            matches!(&error, RuntimeError::Timeout { phase, .. } if phase == "stop"),
            "unexpected kill-timeout error: {error:?}"
        );
        assert_eq!(
            backend.tracked_runtime_count(),
            1,
            "runtime with unconfirmed kill must stay tracked for retry"
        );
        assert!(
            matches!(
                observe_process(&fc_identity).expect("observe live fc"),
                ProcessObservation::Running { .. }
            ),
            "fault-injected kill must leave the process alive"
        );
        assert!(
            owner_path.is_file(),
            "ownership sidecar must remain while the process is not confirmed dead"
        );
        assert!(
            test_pin_live_locked(&pin_files[0]),
            "lifetime pin must stay live-locked after a kill timeout"
        );
        let gc_writer = ObjectStore::new_pack(&config.store);
        gc_writer.init_layout().expect("init gc layout");
        let gc_error = gc_writer
            .gc(false)
            .expect_err("concurrent GC must refuse while lifetime pins are live");
        let gc_text = gc_error.to_string();
        assert!(
            gc_text.contains("gc refused") && gc_text.contains("live child pin"),
            "unexpected live-pin GC error: {gc_text}"
        );
        drop(gc_writer);

        FORCE_LIVE_KILL_TIMEOUT.with(|flag| flag.set(false));
        backend
            .stop_or_kill_live(&call, &config, &paths, &media)
            .expect("retry stop confirms death and releases pins");
        assert_eq!(backend.tracked_runtime_count(), 0);
        assert!(
            wait_until_ms(Duration::from_secs(2), || {
                matches!(
                    observe_process(&fc_identity),
                    Ok(ProcessObservation::Gone) | Ok(ProcessObservation::PidReused { .. })
                )
            }),
            "retry stop must reap the injected-timeout process"
        );
        assert!(
            !pin_files[0].exists(),
            "pin file must be removed after confirmed death"
        );
        assert!(
            !owner_path.exists(),
            "ownership sidecar must be removed after confirmed death"
        );
        assert!(
            !owner_dir.exists(),
            "owner dir must be removed after pin release"
        );

        let gc_writer = ObjectStore::new_pack(&config.store);
        gc_writer.init_layout().expect("init second gc layout");
        gc_writer
            .gc(false)
            .expect("GC succeeds once pins are released");
        drop(gc_writer);
        let reader = ObjectStore::new_pack_read_only(&config.store).expect("open store read-only");
        assert!(
            reader.object_exists(&base),
            "reachable base commit must survive GC"
        );
        assert!(
            !reader.object_exists(&target),
            "unreachable target commit must be reclaimed after pin release"
        );
        assert!(
            !reader.object_exists(&target_tree),
            "unreachable target tree must be reclaimed after pin release"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn wait_until_ms(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if predicate() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    struct FamilySpawnPinCase {
        dir: PathBuf,
        store: PathBuf,
        base_commit: Hash,
        target_commit: Hash,
        target_tree: Hash,
        plan: ForkFamilyPlan,
        children: Vec<ForkChildCall>,
        child_pairs: Vec<ChildSocketPair>,
        runtimes: Vec<SandboxRuntime>,
        child_pins: Vec<Mutex<Option<LifetimeTargetPins>>>,
        pin_files: Vec<PathBuf>,
        owner_dirs: Vec<PathBuf>,
        fake_serve: PathBuf,
        family_log: PathBuf,
    }

    impl Drop for FamilySpawnPinCase {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn family_spawn_pin_case(name: &str) -> FamilySpawnPinCase {
        use std::os::unix::fs::PermissionsExt;
        let dir = helper_temp_dir(name);
        let store = dir.join("pstore");
        fs::create_dir_all(&store).expect("create fixture store");
        fs::write(store.join("version"), b"2\n").expect("write fixture version");
        let objects = ObjectStore::new_pack(&store);
        objects.init_layout().expect("init fixture store");
        let mut mem = MemStore::open(&store).expect("open fixture mem store");
        let base_tree = objects
            .write_tree(&crate::tree_serialize::serialize_tree_v1(&[]))
            .expect("write base tree");
        let target_tree = objects
            .write_tree(&crate::tree_serialize::serialize_tree_v2(&[]))
            .expect("write target tree");
        let base_commit = objects
            .write_commit(&Commit::new(base_tree, Vec::new(), 1))
            .expect("write base commit");
        let page_size = crate::memsnap::PAGE_SIZE as usize;
        let chunk = |fill: u8| {
            let page = vec![fill; page_size];
            let mut body = (page_size as u64).to_le_bytes().to_vec();
            body.extend_from_slice(&page);
            body
        };
        let _zero = mem
            .write_record(b"chunk", &chunk(0))
            .expect("write zero chunk");
        let page_hash = mem
            .write_record(b"chunk", &chunk(0x11))
            .expect("write page chunk");
        let vmstate = b"family-spawn-vmstate";
        let mut tail = (vmstate.len() as u64).to_le_bytes().to_vec();
        tail.extend_from_slice(vmstate);
        let tail_hash = mem.write_record(b"mtail", &tail).expect("write tail");
        let manifest = crate::memsnap::Manifest {
            version: crate::memsnap::MANIFEST_VERSION_FC,
            prefix: Vec::new(),
            section_id: 0,
            instance_id: 0,
            version_id: 0,
            blocks: vec![crate::memsnap::BlockManifest {
                name: b"fc-mem".to_vec(),
                used_length: page_size as u64,
                page_hashes: vec![page_hash],
            }],
            tail_hash,
            branch: "main".into(),
            fs_root: target_tree,
        };
        let manifest_body =
            crate::memsnap::encode_manifest(&manifest).expect("encode fixture manifest");
        let target_manifest = mem
            .write_record(b"mman", &manifest_body)
            .expect("write manifest");
        mem.note_mem_anchor(&target_tree, &target_manifest)
            .expect("note fixture anchor");
        mem.commit().expect("commit fixture mem");
        drop(mem);
        let mut target_commit_obj = Commit::new(target_tree, vec![base_commit], 2);
        target_commit_obj.runtime_snapshot_ref = Some(target_manifest);
        target_commit_obj.runtime_compat = Some(RuntimeCompat::new(
            "firecracker",
            "1.17.0",
            page_size as u64,
            1,
            "machine",
        ));
        let target_commit = objects
            .write_commit(&target_commit_obj)
            .expect("write target commit");
        objects
            .write_ref("main", &target_commit)
            .expect("write fixture main ref");
        drop(objects);
        let checkpoint = CheckpointRef {
            commit: target_commit,
            manifest: Some(target_manifest),
            generation: 1,
        };
        let landed = validate_landed_fork_checkpoint_layered(&store, &[], &checkpoint)
            .expect("fixture checkpoint validates");
        let parent = SandboxHandle {
            sandbox_id: crate::sandbox_runtime::SandboxId::new("sb-fsp-parent").unwrap(),
            generation: 1,
        };
        let child_handles: Vec<SandboxHandle> = (0..2)
            .map(|index| SandboxHandle {
                sandbox_id: crate::sandbox_runtime::SandboxId::new(format!("sb-fsp-c{index}"))
                    .unwrap(),
                generation: 1,
            })
            .collect();
        let child_pairs: Vec<ChildSocketPair> = (0..2)
            .map(|index| {
                ChildSocketPair::for_socket_dir(&dir.join(format!("s{index}")))
                    .expect("fixture child socket pair")
            })
            .collect();
        let op_id = crate::sandbox_runtime::OperationId::new("op-fsp").unwrap();
        let committed = vec![checkpoint.clone()];
        let plan = plan_fork_family(&ForkFamilyRequest {
            op_id: &op_id,
            parent: &parent,
            store: &store,
            parent_stores: &[],
            state: SandboxState::Running,
            capture_mode: CaptureMode::LiveDeferred,
            pending: None,
            committed_checkpoints: &committed,
            boundaries_blocked: false,
            busy: false,
            checkpoint: &landed,
            children: &child_handles,
            child_socket_pairs: &child_pairs,
        })
        .expect("fixture family plan");
        let mut children = Vec::new();
        let mut runtimes = Vec::new();
        let mut child_pins = Vec::new();
        let mut owner_dirs = Vec::new();
        for (index, handle) in child_handles.iter().enumerate() {
            let base = dir.join(format!("c{index}"));
            let mut config = helper_live_config(&base, 200);
            config.store = store.clone();
            config.firecracker = Some(crate::sandbox_runtime::FirecrackerSettings {
                binary: PathBuf::from("/bin/sh"),
                kernel_image: base.join("vmlinuz"),
                initrd: None,
                vcpu_count: 1,
                mem_size_mib: 1,
                boot_args: None,
            });
            let (runtime, paths, _media) = helper_runtime(&base, &config);
            let pins =
                LifetimeTargetPins::acquire(&config, &[], "fork", target_commit, target_manifest)
            .expect("acquire fixture child pins");
            child_pins.push(Mutex::new(Some(pins)));
            owner_dirs.push(config.sandbox_dir.join(TARGET_PIN_OWNER_DIR));
            children.push(ForkChildCall {
                handle: handle.clone(),
                config,
                paths,
                parent_store_layers: Vec::new(),
            });
            runtimes.push(runtime);
        }
        let pin_files: Vec<PathBuf> = fs::read_dir(store.join(PINS_DIR))
            .expect("read fixture pins")
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("runtime-"))
            })
            .collect();
        assert_eq!(pin_files.len(), 2, "fixture pins");
        let fake_serve = dir.join("fake-family-serve.sh");
        fs::write(&fake_serve, "#!/bin/sh\nexec sleep 60\n").expect("write fake serve");
        fs::set_permissions(&fake_serve, fs::Permissions::from_mode(0o755))
            .expect("chmod fake serve");
        let family_log = dir.join("family-serve.log");
        FamilySpawnPinCase {
            dir,
            store,
            base_commit,
            target_commit,
            target_tree,
            plan,
            children,
            child_pairs,
            runtimes,
            child_pins,
            pin_files,
            owner_dirs,
            fake_serve,
            family_log,
        }
    }

    fn family_spawn_stop_child(
        backend: &FirecrackerBackend,
        case: &FamilySpawnPinCase,
        index: usize,
    ) -> Result<BackendStopOutcome, RuntimeError> {
        let child = &case.children[index];
        let op_id = crate::sandbox_runtime::OperationId::new(format!("stop-fsp-{index}")).unwrap();
        let media = sandbox_media_paths(&child.config);
        let call = BackendCall {
            op_id: &op_id,
            handle: &child.handle,
            config: &child.config,
            paths: &child.paths,
            last_published: None,
            committed_checkpoints: &[],
            parent_store_layers: &[],
        };
        backend.stop_or_kill_live(&call, &child.config, &child.paths, &media)
    }

    fn family_spawn_recover_child(
        backend: &FirecrackerBackend,
        case: &FamilySpawnPinCase,
        index: usize,
    ) -> Result<BackendRecoverOutcome, RuntimeError> {
        let child = &case.children[index];
        let op_id =
            crate::sandbox_runtime::OperationId::new(format!("recover-fsp-{index}")).unwrap();
        let call = BackendCall {
            op_id: &op_id,
            handle: &child.handle,
            config: &child.config,
            paths: &child.paths,
            last_published: None,
            committed_checkpoints: &[],
            parent_store_layers: &[],
        };
        backend.recover(&call, None)
    }

    fn establish_retained_partial_family(
        case: &FamilySpawnPinCase,
        backend: &FirecrackerBackend,
    ) -> ProcessIdentity {
        let config = FamilyServeConfig::new(case.fake_serve.clone(), case.family_log.clone())
            .with_ready_timeout_ms(120)
            .with_poll_interval_ms(10)
            .with_stop_policy(
                StopPolicy::default()
                    .with_term_grace_ms(100)
                    .with_kill_grace_ms(300),
            )
            .with_working_dir(&case.dir);
        FORCE_POST_SPAWN_PERSIST_ERROR.with(|flag| flag.set(true));
        crate::sandbox_runtime_family::set_test_family_spawn_kill_timeouts(1);
        let error = match backend.spawn_family_serve_for_fork(
            &case.plan,
            config,
            &case.children,
            &case.child_pairs,
            &case.child_pins,
        ) {
            Err(error) => error,
            Ok(_) => panic!("injected post-spawn family failure unexpectedly succeeded"),
        };
        assert!(
            error
                .to_string()
                .contains("injected post-spawn persistence failure"),
            "unexpected retained-family setup error: {error}"
        );
        for slot in &case.child_pins {
            assert!(lock_unpoisoned(slot).is_none());
        }
        let families = lock_unpoisoned(&backend.families);
        assert_eq!(families.len(), 1);
        let family = families
            .values()
            .next()
            .cloned()
            .expect("registered retained family");
        assert_eq!(family.held_owner_paths().len(), 2);
        family.process_identity()
    }

    fn assert_family_spawn_gc_refused(store: &Path, target_commit: &Hash) {
        let writer = ObjectStore::new_pack(store);
        writer.init_layout().expect("init gc writer");
        let refs = writer.list_refs().expect("list fixture refs");
        if refs
            .iter()
            .any(|(name, target)| name != "main" && target == target_commit)
        {
            for (name, target) in refs {
                if name != "main" && &target == target_commit {
                    assert!(writer.delete_ref(&name).expect("delete target ref"));
                }
            }
        }
        let error = writer
            .gc(true)
            .expect_err("live family spawn pins must refuse GC");
        let text = error.to_string();
        assert!(
            text.contains("gc refused") && text.contains("live child pin"),
            "unexpected gc refusal: {text}"
        );
    }

    fn run_family_spawn_kill_timeout_case(name: &str, post_spawn_failure: bool) {
        let mut case = family_spawn_pin_case(name);
        let backend = FirecrackerBackend::new();
        for (child, runtime) in case.children.iter().zip(case.runtimes.drain(..)) {
            backend.insert_runtime(&child.handle, runtime);
        }
        let config = FamilyServeConfig::new(&case.fake_serve, &case.family_log)
            .with_ready_timeout_ms(120)
            .with_poll_interval_ms(10)
            .with_stop_policy(
                StopPolicy::default()
                    .with_term_grace_ms(100)
                    .with_kill_grace_ms(300),
            )
            .with_working_dir(&case.dir);
        if post_spawn_failure {
            FORCE_POST_SPAWN_PERSIST_ERROR.with(|flag| flag.set(true));
        } else {
            crate::sandbox_runtime_family::set_test_family_spawn_ready_failure(true);
        }
        crate::sandbox_runtime_family::set_test_family_spawn_kill_timeouts(1);
        let error = match backend.spawn_family_serve_for_fork(
            &case.plan,
            config,
            &case.children,
            &case.child_pairs,
            &case.child_pins,
        ) {
            Err(error) => error,
            Ok(_) => panic!("injected family spawn failure unexpectedly succeeded"),
        };
        if post_spawn_failure {
            assert!(
                error
                    .to_string()
                    .contains("injected post-spawn persistence failure"),
                "unexpected post-spawn error: {error}"
            );
        } else {
            assert!(
                error.to_string().contains("memsnap family serve not ready"),
                "unexpected readiness error: {error}"
            );
        }
        for slot in &case.child_pins {
            assert!(
                lock_unpoisoned(slot).is_none(),
                "all child lifetime pins must move into the retained family owner"
            );
        }
        let family = {
            let families = lock_unpoisoned(&backend.families);
            assert_eq!(families.len(), 1, "retained family must be registered");
            families
                .values()
                .next()
                .cloned()
                .expect("registered retained family")
        };
        assert_eq!(
            family.held_owner_paths().len(),
            2,
            "every child sidecar must be retained by family"
        );
        let serve_identity = family.process_identity();
        assert!(
            matches!(
                observe_process(&serve_identity).expect("observe partial serve"),
                ProcessObservation::Running { .. }
            ),
            "injected cleanup kill timeout must leave the partial serve alive"
        );
        for pin in &case.pin_files {
            assert!(
                pin.is_file() && test_pin_live_locked(pin),
                "lifetime pin must stay live-locked: {}",
                pin.display()
            );
        }
        for (child, owner_dir) in case.children.iter().zip(case.owner_dirs.iter()) {
            assert!(
                fs::read_dir(owner_dir)
                    .map(|mut entries| entries.next().is_some())
                    .unwrap_or(false),
                "child pin owner sidecar must remain: {}",
                owner_dir.display()
            );
            let records = read_persisted_processes(&child.paths);
            assert!(
                records.iter().any(|record| {
                    record.role == "serve" && record.identity == Some(serve_identity)
                }),
                "persisted serve identity must be recorded for child {}",
                child.handle.sandbox_id.as_str()
            );
            let cell = backend
                .runtime(&child.handle)
                .expect("pre-created child runtime retained");
            assert!(
                lock_unpoisoned(&cell).family.is_some(),
                "pre-created child runtime must be linked to the retained family"
            );
        }
        {
            let writer = ObjectStore::new_pack(&case.store);
            writer.init_layout().expect("init target-ref writer");
            writer
                .write_ref("main", &case.base_commit)
                .expect("move main ref to base");
            drop(writer);
        }
        assert_family_spawn_gc_refused(&case.store, &case.target_commit);

        family_spawn_stop_child(&backend, &case, 0).expect("stop first child");
        assert!(
            matches!(
                observe_process(&serve_identity).expect("observe shared partial serve"),
                ProcessObservation::Running { .. }
            ),
            "partial family serve must remain until the final child release"
        );
        for pin in &case.pin_files {
            assert!(
                pin.is_file() && test_pin_live_locked(pin),
                "pin must stay live-locked after first child stop: {}",
                pin.display()
            );
        }
        for owner_dir in &case.owner_dirs {
            assert!(
                fs::read_dir(owner_dir)
                    .map(|mut entries| entries.next().is_some())
                    .unwrap_or(false),
                "sidecar must remain after first child stop: {}",
                owner_dir.display()
            );
        }
        assert_family_spawn_gc_refused(&case.store, &case.target_commit);

        family_spawn_stop_child(&backend, &case, 1).expect("stop last child retries serve reaping");
        assert!(
            wait_until_ms(Duration::from_secs(2), || {
                matches!(
                    observe_process(&serve_identity),
                    Ok(ProcessObservation::Gone) | Ok(ProcessObservation::PidReused { .. })
                )
            }),
            "retry stop must reap the retained partial serve"
        );
        assert!(
            lock_unpoisoned(&backend.families).is_empty(),
            "confirmed family shutdown must unregister the retained family"
        );
        for pin in &case.pin_files {
            assert!(!pin.exists(), "pin must be removed after confirmed reap");
        }
        for owner_dir in &case.owner_dirs {
            assert!(!owner_dir.exists(), "owner sidecar dir must be removed");
        }
        let writer = ObjectStore::new_pack(&case.store);
        writer.init_layout().expect("init final gc writer");
        writer
            .gc(true)
            .expect("GC must succeed once retained pins are released");
        drop(writer);
        let reader =
            ObjectStore::new_pack_read_only(&case.store).expect("open fixture store read-only");
        assert!(reader.object_exists(&case.base_commit));
        assert!(
            !reader.object_exists(&case.target_commit),
            "unreachable target commit must be reclaimed after retry"
        );
        assert!(
            !reader.object_exists(&case.target_tree),
            "unreachable target tree must be reclaimed after retry"
        );
    }

    #[test]
    fn family_spawn_post_spawn_kill_timeout_retains_pins_gc_and_stop_retry() {
        run_family_spawn_kill_timeout_case("fsp-post", true);
    }

    #[test]
    fn family_spawn_readiness_kill_timeout_retains_pins_gc_and_stop_retry() {
        run_family_spawn_kill_timeout_case("fsp-ready", false);
    }

    fn run_retained_partial_final_child_direct_timeout_case(name: &str, use_recover: bool) {
        let mut case = family_spawn_pin_case(name);
        let backend = FirecrackerBackend::new();
        let mut direct_identities = Vec::new();
        for (child, runtime) in case.children.iter().zip(case.runtimes.drain(..)) {
            direct_identities.push(
                runtime
                    .firecracker
                    .expect("fixture direct process handle")
                    .identity,
            );
            backend.insert_runtime(&child.handle, runtime);
        }
        let serve_identity = establish_retained_partial_family(&case, &backend);
        {
            let writer = ObjectStore::new_pack(&case.store);
            writer.init_layout().expect("init target-ref writer");
            writer
                .write_ref("main", &case.base_commit)
                .expect("move main ref to base");
            drop(writer);
        }
        // One sibling is stopped while the retained partial family remains
        // owned by the final child.
        family_spawn_stop_child(&backend, &case, 0).expect("stop sibling child");
        assert!(
            wait_until_ms(Duration::from_secs(2), || {
                matches!(
                    observe_process(&direct_identities[0]),
                    Ok(ProcessObservation::Gone) | Ok(ProcessObservation::PidReused { .. })
                )
            }),
            "stopped sibling direct process must be reaped"
        );
        assert!(
            matches!(
                observe_process(&serve_identity).expect("observe retained partial serve"),
                ProcessObservation::Running { .. }
            ),
            "partial family serve must stay alive while final child refs it"
        );
        for pin in &case.pin_files {
            assert!(pin.is_file() && test_pin_live_locked(pin));
        }
        for owner_dir in &case.owner_dirs {
            assert!(
                fs::read_dir(owner_dir)
                    .map(|mut entries| entries.next().is_some())
                    .unwrap_or(false),
                "both child sidecars must remain after sibling stop"
            );
        }
        assert_family_spawn_gc_refused(&case.store, &case.target_commit);

        // Direct kill timeout on the final child must keep the family ref,
        // linked runtime, held pins and sidecars untouched.
        FORCE_LIVE_KILL_TIMEOUT.with(|flag| flag.set(true));
        let error = if use_recover {
            family_spawn_recover_child(&backend, &case, 1)
                .err()
                .expect("recover final child must fail on direct kill timeout")
        } else {
            family_spawn_stop_child(&backend, &case, 1)
                .err()
                .expect("stop final child must fail on direct kill timeout")
        };
        assert!(
            matches!(&error, RuntimeError::Timeout { phase, .. } if phase == "stop"),
            "unexpected final-child direct timeout error: {error:?}"
        );
        assert_eq!(backend.tracked_runtime_count(), 1);
        let final_key = FirecrackerBackend::key(&case.children[1].handle);
        let final_cell = backend
            .runtime(&case.children[1].handle)
            .expect("final child runtime must be reinserted");
        {
            let runtime = lock_unpoisoned(&final_cell);
            assert!(
                runtime.family.is_some(),
                "direct kill failure must keep the child's family reference"
            );
            assert!(
                runtime.target_pins.is_none(),
                "retained partial family must still own the pins"
            );
            assert_eq!(
                runtime
                    .firecracker
                    .expect("failed direct kill restores handle")
                    .identity,
                direct_identities[1]
            );
        }
        assert!(
            matches!(
                observe_process(&direct_identities[1]).expect("observe final direct process"),
                ProcessObservation::Running { .. }
            ),
            "direct process must survive the injected kill timeout"
        );
        let family = {
            let families = lock_unpoisoned(&backend.families);
            assert_eq!(
                families.len(),
                1,
                "family must remain registered on direct kill failure"
            );
            families.values().next().cloned().expect("retained family")
        };
        assert!(
            family.has_ref(&final_key),
            "final child's family reference must remain held"
        );
        assert_eq!(family.process_identity(), serve_identity);
        assert_eq!(family.held_owner_paths().len(), 2);
        assert!(
            matches!(
                observe_process(&serve_identity).expect("observe surviving partial serve"),
                ProcessObservation::Running { .. }
            ),
            "family serve must not be shut down on direct kill failure"
        );
        for pin in &case.pin_files {
            assert!(
                pin.is_file() && test_pin_live_locked(pin),
                "lifetime pin must stay live-locked after final-child direct timeout: {}",
                pin.display()
            );
        }
        for owner_dir in &case.owner_dirs {
            assert!(
                fs::read_dir(owner_dir)
                    .map(|mut entries| entries.next().is_some())
                    .unwrap_or(false),
                "ownership sidecar must stay present: {}",
                owner_dir.display()
            );
        }
        assert_family_spawn_gc_refused(&case.store, &case.target_commit);

        FORCE_LIVE_KILL_TIMEOUT.with(|flag| flag.set(false));
        if use_recover {
            family_spawn_recover_child(&backend, &case, 1)
                .expect("recover retry confirms final direct death and releases family pins");
        } else {
            family_spawn_stop_child(&backend, &case, 1)
                .expect("stop retry confirms final direct death and releases family pins");
        }
        assert!(
            wait_until_ms(Duration::from_secs(2), || {
                matches!(
                    observe_process(&direct_identities[1]),
                    Ok(ProcessObservation::Gone) | Ok(ProcessObservation::PidReused { .. })
                ) && matches!(
                    observe_process(&serve_identity),
                    Ok(ProcessObservation::Gone) | Ok(ProcessObservation::PidReused { .. })
                )
            }),
            "retry must reap final direct process and retained family serve"
        );
        assert_eq!(backend.tracked_runtime_count(), 0);
        assert!(
            lock_unpoisoned(&backend.families).is_empty(),
            "confirmed final owner reaping must unregister the family"
        );
        for pin in &case.pin_files {
            assert!(!pin.exists(), "pin must be removed after confirmed reap");
        }
        for owner_dir in &case.owner_dirs {
            assert!(
                !owner_dir.exists(),
                "sidecar dir must be removed after confirmed reap"
            );
        }
        let writer = ObjectStore::new_pack(&case.store);
        writer.init_layout().expect("init final gc writer");
        writer
            .gc(true)
            .expect("GC must succeed once final owner pins are released");
        drop(writer);
        let reader =
            ObjectStore::new_pack_read_only(&case.store).expect("open fixture store read-only");
        assert!(reader.object_exists(&case.base_commit));
        assert!(!reader.object_exists(&case.target_commit));
        assert!(!reader.object_exists(&case.target_tree));
    }

    #[test]
    fn retained_partial_final_child_direct_timeout_stop_retry() {
        run_retained_partial_final_child_direct_timeout_case("rpf-stop", false);
    }

    #[test]
    fn retained_partial_final_child_direct_timeout_recover_retry() {
        run_retained_partial_final_child_direct_timeout_case("rpf-recover", true);
    }

    fn run_retained_partial_runtime_absent_case(name: &str, use_recover: bool) {
        let mut case = family_spawn_pin_case(name);
        let backend = FirecrackerBackend::new();
        for (child, runtime) in case.children.iter().zip(case.runtimes.drain(..)) {
            backend.insert_runtime(&child.handle, runtime);
        }
        let serve_identity = establish_retained_partial_family(&case, &backend);
        {
            let writer = ObjectStore::new_pack(&case.store);
            writer.init_layout().expect("init target-ref writer");
            writer
                .write_ref("main", &case.base_commit)
                .expect("move main ref to base");
            drop(writer);
        }
        family_spawn_stop_child(&backend, &case, 0).expect("stop sibling child");
        // Remove the final child's runtime without releasing its family ref,
        // leaving a registered retained-partial family with live pins while
        // only the persisted serve identity remains for reaping.
        let final_key = FirecrackerBackend::key(&case.children[1].handle);
        let final_cell = lock_unpoisoned(&backend.runtimes)
            .remove(&final_key)
            .expect("final child runtime");
        drop(final_cell);
        assert!(
            matches!(
                observe_process(&serve_identity).expect("observe retained partial serve"),
                ProcessObservation::Running { .. }
            ),
            "family serve must stay alive after final runtime removal"
        );
        for pin in &case.pin_files {
            assert!(
                pin.is_file() && test_pin_live_locked(pin),
                "runtime-absent cleanup must retain live pins before retry"
            );
        }
        for owner_dir in &case.owner_dirs {
            assert!(owner_dir.is_dir());
        }
        assert_family_spawn_gc_refused(&case.store, &case.target_commit);

        if use_recover {
            family_spawn_recover_child(&backend, &case, 1)
                .expect("runtime-absent recover releases final family ref after persisted reap");
        } else {
            family_spawn_stop_child(&backend, &case, 1)
                .expect("runtime-absent stop releases final family ref after persisted reap");
        }
        assert!(
            wait_until_ms(Duration::from_secs(2), || {
                matches!(
                    observe_process(&serve_identity),
                    Ok(ProcessObservation::Gone) | Ok(ProcessObservation::PidReused { .. })
                )
            }),
            "runtime-absent retry must reap the persisted family serve"
        );
        assert!(lock_unpoisoned(&backend.families).is_empty());
        for pin in &case.pin_files {
            assert!(
                !pin.exists(),
                "pin must be removed after confirmed persisted reap"
            );
        }
        for owner_dir in &case.owner_dirs {
            assert!(
                !owner_dir.exists(),
                "sidecar dir must be removed after confirmed reap"
            );
        }
        let writer = ObjectStore::new_pack(&case.store);
        writer.init_layout().expect("init final gc writer");
        writer
            .gc(true)
            .expect("GC must succeed once runtime-absent family pins are released");
        drop(writer);
        let reader =
            ObjectStore::new_pack_read_only(&case.store).expect("open fixture store read-only");
        assert!(reader.object_exists(&case.base_commit));
        assert!(!reader.object_exists(&case.target_commit));
        assert!(!reader.object_exists(&case.target_tree));
    }

    #[test]
    fn retained_partial_runtime_absent_stop_releases_family_after_persisted_reap() {
        run_retained_partial_runtime_absent_case("rpa-stop", false);
    }

    #[test]
    fn retained_partial_runtime_absent_recover_releases_family_after_persisted_reap() {
        run_retained_partial_runtime_absent_case("rpa-recover", true);
    }
}
