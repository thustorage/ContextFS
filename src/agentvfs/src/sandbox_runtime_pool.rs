//! Phase 3 pure Firecracker warm pool for the Sandbox Runtime.
//!
//! The pool owns a bounded set of pre-boot Firecracker processes. A slot is
//! spawned with only `--api-sock` and `--id` (working directory its own slot
//! directory, stdin the slot FIFO, stdout/stderr the slot logs). It receives
//! no boot configuration: no `/machine-config`, `/boot-source`, `/fs/*`, or
//! `/actions` request and no boot/device config file is written. A slot never
//! contains nydusd, memsnap serve, authority, store, branch, manifest, ref,
//! or writer-lease state — store-owning daemons are never pooled.
//!
//! # Synchronous lifecycle and API
//!
//! Everything is synchronous and pull-driven: there is no background thread
//! and no per-sandbox supervisor thread.
//!
//! - [`FcWarmPool::open`] validates the config, takes a non-blocking
//!   [`RuntimeLease`] on the pool root (a second live owner fails with
//!   [`WarmPoolError::PoolOwned`]), and recovers any crashed predecessor:
//!   recorded slot processes are classified against `/proc` through
//!   [`crate::sandbox_runtime_process::recover_process`], alive orphans are
//!   killed by verified `(pid, start_time_ticks)` identity and process group,
//!   PID-reused records are never signalled, and stale sockets/FIFOs/slot
//!   directories are removed. The rebuildable cache reuses the existing
//!   [`ProcessStateStore`] JSON format.
//! - [`FcWarmPool::replenish`] synchronously spawns slots with a matching
//!   [`WarmPoolShape`] up to a target count and waits for bounded readiness
//!   (socket file plus a Firecracker `GET /version` response in
//!   `ready_timeout_ms`). Capacity is bounded by [`MAX_WARM_POOL_CAPACITY`];
//!   exceeding it fails explicitly with [`WarmPoolError::Backpressure`].
//! - [`FcWarmPool::claim`] is one-shot: it removes a live slot with an
//!   exactly matching shape, removes its process-state record, and transfers
//!   ownership of the whole [`ProcessSupervisor`] plus [`ProcessHandle`]
//!   (pidfd, `/proc` identity, process group) to the caller inside a
//!   [`ClaimedFcSlot`]. A claimed slot is never returned to the pool or
//!   reused. A different shape fails with [`WarmPoolError::WrongShape`]; no
//!   matching slot fails with [`WarmPoolError::Exhausted`] after pruning dead
//!   slots.
//! - [`FcWarmPool::spawn_cold`] is the explicit cold fallback: it spawns one
//!   fresh pre-boot slot synchronously and hands it to the caller without
//!   occupying warm capacity. Exhaustion is still reported explicitly by
//!   [`FcWarmPool::claim`]; callers choose whether to fall back.
//! - [`FcWarmPool::prune`] reaps and removes dead warm slots without claiming
//!   anything.
//! - [`FcWarmPool::close`] (also run by `Drop`) stops every remaining slot
//!   with the configured TERM→KILL escalation and owned process group
//!   cleanup, removes sockets/FIFOs/slot directories, writes an empty state
//!   cache that preserves the monotonic slot sequence, and releases the pool
//!   lease. `close` never touches an already-claimed slot.
//!
//! Slot ids are monotonic and persisted in the rebuildable cache so a
//! restart never reissues a slot id or slot directory. Per-slot sockets are
//! derived from the validated `socket_dir` through
//! [`crate::sandbox_runtime_process::short_socket_path`], staying within the
//! Linux `sun_path` bound. Each slot is owned by one [`ProcessSupervisor`]
//! (no threads); transferring the supervisor and handle together keeps
//! pidfd/identity/group ownership intact and never splits ownership.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::sandbox_runtime::sandbox_runtime_fc::{
    ensure_fifo, open_fifo_nonblocking, unix_http_request,
};
use crate::sandbox_runtime::{FirecrackerSettings, RuntimeError};
use crate::sandbox_runtime_process::{
    ensure_socket_dir, observe_process, open_verified_pidfd, probe_unix_socket, recover_process,
    short_socket_path, validate_socket_path, ExitInfo, LeaseHolder, ProcessError, ProcessHandle,
    ProcessIdentity, ProcessObservation, ProcessRecovery, ProcessRecoveryReport, ProcessRecord,
    ProcessSpec, ProcessStateRecord, ProcessStateRecovery, ProcessStateStatus, ProcessStateStore,
    ProcessSupervisor, ReadyPolicy, RuntimeLease, SocketProbe, StdioSpec, StopOutcome, StopPolicy,
};

/// Environment variable removed from every pooled Firecracker process so a
/// warm slot can never inherit a memserve registration endpoint.
const MEMSERVE_SOCK_ENV: &str = "AGENTVFS_MEMSERVE_SOCK";

/// Upper bound on warm slots in one pool.
pub const MAX_WARM_POOL_CAPACITY: usize = 32;
/// Maximum byte length of a pool id.
pub const MAX_POOL_ID_BYTES: usize = 32;
/// Rebuildable process-state cache file written under the pool root.
pub const WARM_POOL_STATE_FILE: &str = "process-state.json";
/// Process role recorded for every warm slot.
pub const WARM_SLOT_ROLE: &str = "firecracker-warm";
/// Slot FIFO leaf name inside the slot directory.
pub const WARM_SLOT_FIFO_FILE: &str = "fifo";
/// Slot guest serial log leaf name inside the slot directory.
pub const WARM_SLOT_GUEST_LOG_FILE: &str = "guest.log";
/// Slot Firecracker log leaf name inside the slot directory.
pub const WARM_SLOT_FIRECRACKER_LOG_FILE: &str = "fc.log";

const SLOT_DIR_PREFIX: &str = "slot-";
const POOL_STATE_CACHE_FORMAT: u32 = 1;
const SLOT_EXTRA_FORMAT: u32 = 1;
const READY_PROBE_TIMEOUT_MS: u64 = 250;
const CLAIM_PROBE_TIMEOUT_MS: u64 = 250;
const CLAIMED_CLEANUP_WAIT_MS: u64 = 1_000;
const CLEANUP_POLL_MS: u64 = 5;
const DEFAULT_READY_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_POLL_INTERVAL_MS: u64 = 20;
const DEFAULT_TERM_GRACE_MS: u64 = 10_000;
const DEFAULT_KILL_GRACE_MS: u64 = 5_000;

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ---------------------------------------------------------------------------
// Shape, config and typed errors
// ---------------------------------------------------------------------------

/// Exact Firecracker VM shape matched by a warm slot. The fields come from
/// [`FirecrackerSettings`]; they are pool-side metadata used for exact claim
/// matching and are never applied to the pre-boot process by this module.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WarmPoolShape {
    pub firecracker_binary: PathBuf,
    pub kernel_image: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initrd: Option<PathBuf>,
    pub vcpu_count: u8,
    pub mem_size_mib: u64,
    pub boot_args: String,
}

impl WarmPoolShape {
    pub fn from_firecracker(settings: &FirecrackerSettings) -> Self {
        Self {
            firecracker_binary: settings.binary.clone(),
            kernel_image: settings.kernel_image.clone(),
            initrd: settings.initrd.clone(),
            vcpu_count: settings.vcpu_count,
            mem_size_mib: settings.mem_size_mib,
            boot_args: settings.boot_args_or_default().to_string(),
        }
    }

    pub fn validate(&self) -> Result<(), WarmPoolError> {
        for (field, path) in [
            ("shape.firecracker_binary", Some(&self.firecracker_binary)),
            ("shape.kernel_image", Some(&self.kernel_image)),
            ("shape.initrd", self.initrd.as_ref()),
        ] {
            if let Some(path) = path {
                if let Some(reason) = path_validation_error(field, path) {
                    return Err(WarmPoolError::InvalidShape { reason });
                }
            }
        }
        if self.vcpu_count == 0 {
            return Err(WarmPoolError::InvalidShape {
                reason: "shape.vcpu_count must be non-zero".into(),
            });
        }
        if self.mem_size_mib == 0 {
            return Err(WarmPoolError::InvalidShape {
                reason: "shape.mem_size_mib must be non-zero".into(),
            });
        }
        if self.boot_args.is_empty() || self.boot_args.as_bytes().contains(&0) {
            return Err(WarmPoolError::InvalidShape {
                reason: "shape.boot_args must be non-empty and must not contain NUL".into(),
            });
        }
        Ok(())
    }
}

/// Configuration of one pure-FC warm pool. `root_dir` holds the rebuildable
/// process-state cache and per-slot directories; `socket_dir` holds the
/// short SUN_LEN-safe per-slot Firecracker API sockets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WarmPoolConfig {
    pub pool_id: String,
    pub root_dir: PathBuf,
    pub socket_dir: PathBuf,
    pub capacity: usize,
    pub ready_timeout_ms: u64,
    pub poll_interval_ms: u64,
    pub term_grace_ms: u64,
    pub kill_grace_ms: u64,
}

impl WarmPoolConfig {
    pub fn new(
        pool_id: impl Into<String>,
        root_dir: impl Into<PathBuf>,
        socket_dir: impl Into<PathBuf>,
        capacity: usize,
    ) -> Self {
        Self {
            pool_id: pool_id.into(),
            root_dir: root_dir.into(),
            socket_dir: socket_dir.into(),
            capacity,
            ready_timeout_ms: DEFAULT_READY_TIMEOUT_MS,
            poll_interval_ms: DEFAULT_POLL_INTERVAL_MS,
            term_grace_ms: DEFAULT_TERM_GRACE_MS,
            kill_grace_ms: DEFAULT_KILL_GRACE_MS,
        }
    }

    pub fn with_timeouts(
        mut self,
        ready_timeout_ms: u64,
        poll_interval_ms: u64,
        term_grace_ms: u64,
        kill_grace_ms: u64,
    ) -> Self {
        self.ready_timeout_ms = ready_timeout_ms;
        self.poll_interval_ms = poll_interval_ms;
        self.term_grace_ms = term_grace_ms;
        self.kill_grace_ms = kill_grace_ms;
        self
    }

    pub fn validate(&self) -> Result<(), WarmPoolError> {
        if let Some(reason) = pool_id_validation_error(&self.pool_id) {
            return Err(WarmPoolError::InvalidConfig { reason });
        }
        if let Some(reason) = path_validation_error("root_dir", &self.root_dir) {
            return Err(WarmPoolError::InvalidConfig { reason });
        }
        validate_socket_path(&self.socket_dir)
            .map_err(|error| WarmPoolError::InvalidConfig {
                reason: error.to_string(),
            })?;
        // Ensure at least the minimum hashed socket leaf can fit under the
        // configured socket directory.
        short_socket_path(&self.socket_dir, "probe").map_err(|error| {
            WarmPoolError::InvalidConfig {
                reason: error.to_string(),
            }
        })?;
        if self.capacity == 0 || self.capacity > MAX_WARM_POOL_CAPACITY {
            return Err(WarmPoolError::InvalidConfig {
                reason: format!(
                    "capacity must be 1..={MAX_WARM_POOL_CAPACITY}, got {}",
                    self.capacity
                ),
            });
        }
        for (field, value) in [
            ("ready_timeout_ms", self.ready_timeout_ms),
            ("poll_interval_ms", self.poll_interval_ms),
            ("term_grace_ms", self.term_grace_ms),
            ("kill_grace_ms", self.kill_grace_ms),
        ] {
            if value == 0 {
                return Err(WarmPoolError::InvalidConfig {
                    reason: format!("{field} must be non-zero"),
                });
            }
        }
        Ok(())
    }

    fn stop_policy(&self) -> StopPolicy {
        StopPolicy::default()
            .with_term_grace_ms(self.term_grace_ms)
            .with_kill_grace_ms(self.kill_grace_ms)
            .with_process_group(true)
    }
}

fn path_validation_error(field: &str, path: &Path) -> Option<String> {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.is_empty() {
        return Some(format!("{field} must not be empty"));
    }
    if bytes.contains(&0) {
        return Some(format!("{field} must not contain NUL"));
    }
    if !path.is_absolute() {
        return Some(format!("{field} must be absolute"));
    }
    None
}

fn pool_id_validation_error(pool_id: &str) -> Option<String> {
    if pool_id.is_empty() || pool_id.len() > MAX_POOL_ID_BYTES {
        return Some(format!(
            "pool_id must be 1..={MAX_POOL_ID_BYTES} bytes, got {}",
            pool_id.len()
        ));
    }
    if !pool_id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Some("pool_id must contain only ASCII alphanumerics and '-'".into());
    }
    None
}

/// Structured warm-pool error. Exhaustion, wrong-shape, backpressure and
/// closed-pool conditions are explicit variants rather than hidden cold
/// spawns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WarmPoolError {
    InvalidConfig {
        reason: String,
    },
    InvalidShape {
        reason: String,
    },
    PoolOwned {
        path: String,
        holder: Option<LeaseHolder>,
    },
    Exhausted {
        shape: Box<WarmPoolShape>,
        capacity: usize,
        live: usize,
    },
    WrongShape {
        requested: Box<WarmPoolShape>,
        available: Vec<WarmPoolShape>,
    },
    Backpressure {
        shape: Box<WarmPoolShape>,
        target: usize,
        capacity: usize,
        live: usize,
    },
    Closed,
    StateIo {
        path: String,
        reason: String,
    },
    StateInvalid {
        path: String,
        reason: String,
    },
    Io {
        path: String,
        reason: String,
    },
    Process {
        slot_id: Option<u64>,
        error: ProcessError,
    },
    ChildExited {
        slot_id: u64,
        status: i32,
    },
    ReadyTimeout {
        slot_id: u64,
        timeout_ms: u64,
    },
    SlotDied {
        slot_id: u64,
        reason: String,
    },
    OrphanCleanup {
        slot_id: Option<u64>,
        pid: Option<u32>,
        reason: String,
    },
    CleanupIncomplete {
        failures: Vec<String>,
    },
}

impl fmt::Display for WarmPoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WarmPoolError::InvalidConfig { reason } => write!(f, "invalid warm pool config: {reason}"),
            WarmPoolError::InvalidShape { reason } => write!(f, "invalid warm pool shape: {reason}"),
            WarmPoolError::PoolOwned { path, holder } => match holder {
                Some(holder) => write!(
                    f,
                    "warm pool lease {path} is held by '{}' (pid {}, start {})",
                    holder.holder, holder.pid, holder.start_time_ticks
                ),
                None => write!(f, "warm pool lease {path} is already held"),
            },
            WarmPoolError::Exhausted {
                shape,
                capacity,
                live,
            } => write!(
                f,
                "warm pool exhausted for shape {}: capacity {capacity}, live {live}",
                shape.firecracker_binary.display()
            ),
            WarmPoolError::WrongShape {
                requested,
                available,
            } => write!(
                f,
                "warm pool has no slot of requested shape {} ({} available shape(s))",
                requested.firecracker_binary.display(),
                available.len()
            ),
            WarmPoolError::Backpressure {
                shape,
                target,
                capacity,
                live,
            } => write!(
                f,
                "warm pool backpressure: target {target} for shape {} with {live} live and capacity {capacity}",
                shape.firecracker_binary.display()
            ),
            WarmPoolError::Closed => f.write_str("warm pool is closed"),
            WarmPoolError::StateIo { path, reason } => {
                write!(f, "warm pool state I/O at {path}: {reason}")
            }
            WarmPoolError::StateInvalid { path, reason } => {
                write!(f, "invalid warm pool state at {path}: {reason}")
            }
            WarmPoolError::Io { path, reason } => write!(f, "warm pool I/O at {path}: {reason}"),
            WarmPoolError::Process { slot_id, error } => match slot_id {
                Some(slot_id) => write!(f, "slot {slot_id} process error: {error}"),
                None => write!(f, "process error: {error}"),
            },
            WarmPoolError::ChildExited { slot_id, status } => {
                write!(f, "warm slot {slot_id} exited with status {status}")
            }
            WarmPoolError::ReadyTimeout {
                slot_id,
                timeout_ms,
            } => write!(
                f,
                "warm slot {slot_id} did not become ready within {timeout_ms}ms"
            ),
            WarmPoolError::SlotDied { slot_id, reason } => {
                write!(f, "claimed warm slot {slot_id} died: {reason}")
            }
            WarmPoolError::OrphanCleanup {
                slot_id,
                pid,
                reason,
            } => write!(
                f,
                "orphan cleanup failed (slot {slot_id:?}, pid {pid:?}): {reason}"
            ),
            WarmPoolError::CleanupIncomplete { failures } => {
                write!(f, "warm pool cleanup incomplete: {}", failures.join("; "))
            }
        }
    }
}

impl std::error::Error for WarmPoolError {}

impl From<WarmPoolError> for RuntimeError {
    fn from(error: WarmPoolError) -> Self {
        match error {
            WarmPoolError::PoolOwned { path, holder } => RuntimeError::WriterLeaseHeld {
                detail: format!("warm pool lease {path} held: {holder:?}"),
            },
            WarmPoolError::Process { error, .. } => error.to_runtime_error(),
            WarmPoolError::ChildExited { slot_id, status } => RuntimeError::ChildExited {
                child: slot_id,
                status,
            },
            WarmPoolError::ReadyTimeout {
                timeout_ms, ..
            } => RuntimeError::Timeout {
                phase: "firecracker-warm-ready".into(),
                timeout_ms,
            },
            other => RuntimeError::InvalidRequest {
                reason: other.to_string(),
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Public reports and snapshots
// ---------------------------------------------------------------------------

/// Rebuildable-cache recovery summary produced by [`FcWarmPool::open`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoolRecoveryReport {
    pub records_recovered: usize,
    pub live_orphans_killed: usize,
    pub zombies_cleaned: usize,
    pub already_gone: usize,
    pub pid_reused_untouched: usize,
    pub stale_sockets_removed: usize,
    pub stale_slot_dirs_removed: usize,
    pub next_slot_seq: u64,
}

/// Outcome of a synchronous [`FcWarmPool::replenish`] call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplenishReport {
    pub shape: WarmPoolShape,
    pub requested: usize,
    pub spawned: usize,
    pub live: usize,
    pub total_live: usize,
    pub capacity: usize,
}

/// One removed dead warm slot reported by [`FcWarmPool::prune`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrunedWarmSlot {
    pub slot_id: u64,
    pub identity: ProcessIdentity,
    pub shape: WarmPoolShape,
}

/// Outcome of [`FcWarmPool::prune`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PruneReport {
    pub removed: Vec<PrunedWarmSlot>,
}

/// Outcome of [`FcWarmPool::close`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloseReport {
    pub already_closed: bool,
    pub slots_closed: usize,
}

/// Snapshot of one warm slot in [`FcWarmPool::status`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WarmSlotStatus {
    pub slot_id: u64,
    pub shape: WarmPoolShape,
    pub identity: ProcessIdentity,
    pub api_socket: PathBuf,
    pub slot_dir: PathBuf,
    pub fifo_path: PathBuf,
    pub guest_log: PathBuf,
    pub fc_log: PathBuf,
}

/// Point-in-time status snapshot (does not reap or mutate the pool).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WarmPoolStatus {
    pub pool_id: String,
    pub capacity: usize,
    pub closed: bool,
    pub next_slot_seq: u64,
    pub warming: usize,
    pub slots: Vec<WarmSlotStatus>,
}

// ---------------------------------------------------------------------------
// Internal slot/state types
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SlotStateExtra {
    format: u32,
    slot_id: u64,
    slot_dir: PathBuf,
    fifo: PathBuf,
    guest_log: PathBuf,
    fc_log: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolStateCache {
    format: u32,
    pool_id: String,
    next_slot_seq: u64,
}

struct SlotRecord {
    status: ProcessStateStatus,
    identity: Option<ProcessIdentity>,
    shape: WarmPoolShape,
    slot_dir: PathBuf,
    api_socket: PathBuf,
    fifo_path: PathBuf,
    guest_log: PathBuf,
    fc_log: PathBuf,
}

struct PoolSlot {
    slot_id: u64,
    shape: WarmPoolShape,
    slot_dir: PathBuf,
    api_socket: PathBuf,
    fifo_path: PathBuf,
    guest_log: PathBuf,
    fc_log: PathBuf,
    fifo: File,
    supervisor: ProcessSupervisor,
    handle: ProcessHandle,
}

impl PoolSlot {
    fn summary(&self) -> PrunedWarmSlot {
        PrunedWarmSlot {
            slot_id: self.slot_id,
            identity: self.handle.identity,
            shape: self.shape.clone(),
        }
    }
}

struct PoolInner {
    closed: bool,
    next_slot_seq: u64,
    slots: BTreeMap<u64, PoolSlot>,
    records: BTreeMap<u64, SlotRecord>,
}

#[derive(Clone, Copy, Debug, Default)]
struct SlotFileCleanup {
    socket_removed: bool,
    dir_removed: bool,
}

fn slot_dir_for(root_dir: &Path, slot_id: u64) -> PathBuf {
    root_dir.join(format!("{SLOT_DIR_PREFIX}{slot_id}"))
}

fn slot_process_key(slot_id: u64) -> String {
    format!("{SLOT_DIR_PREFIX}{slot_id}")
}

fn parse_slot_id_from_key(key: &str) -> Option<u64> {
    let rest = key.strip_prefix(SLOT_DIR_PREFIX)?;
    let id = rest.parse::<u64>().ok()?;
    (id.to_string() == rest).then_some(id)
}

fn pool_state_sandbox_id(pool_id: &str) -> String {
    format!("fc-warm-pool:{pool_id}")
}

fn validate_owned_slot_dir(root_dir: &Path, slot_dir: &Path, expected_id: Option<u64>) -> bool {
    if slot_dir.parent() != Some(root_dir) {
        return false;
    }
    let Some(name) = slot_dir.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let Some(rest) = name.strip_prefix(SLOT_DIR_PREFIX) else {
        return false;
    };
    let Ok(id) = rest.parse::<u64>() else {
        return false;
    };
    if id.to_string() != rest {
        return false;
    }
    match expected_id {
        Some(expected) => id == expected,
        None => true,
    }
}

fn slot_api_socket_path(config: &WarmPoolConfig, slot_id: u64) -> Result<PathBuf, WarmPoolError> {
    let name = format!("wf-{}-{slot_id}.sock", config.pool_id);
    let path = short_socket_path(&config.socket_dir, &name).map_err(|error| {
        WarmPoolError::InvalidConfig {
            reason: error.to_string(),
        }
    })?;
    validate_socket_path(&path).map_err(|error| WarmPoolError::InvalidConfig {
        reason: error.to_string(),
    })?;
    Ok(path)
}

fn is_socket_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_socket())
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// The warm pool
// ---------------------------------------------------------------------------

pub struct FcWarmPool {
    config: WarmPoolConfig,
    state_store: ProcessStateStore,
    lease: Mutex<Option<RuntimeLease>>,
    replenish_lock: Mutex<()>,
    inner: Mutex<PoolInner>,
    initial_recovery: PoolRecoveryReport,
}

impl FcWarmPool {
    /// Open (or restart) a pool. Recovers crashed-predecessor orphans and
    /// stale slot artifacts before accepting slots; a live second owner of
    /// the same root fails with [`WarmPoolError::PoolOwned`].
    pub fn open(config: WarmPoolConfig) -> Result<Self, WarmPoolError> {
        config.validate()?;
        fs::create_dir_all(&config.root_dir).map_err(|error| WarmPoolError::Io {
            path: config.root_dir.display().to_string(),
            reason: format!("create pool root: {error}"),
        })?;
        fs::set_permissions(&config.root_dir, fs::Permissions::from_mode(0o700)).map_err(
            |error| WarmPoolError::Io {
                path: config.root_dir.display().to_string(),
                reason: format!("chmod pool root 0700: {error}"),
            },
        )?;
        ensure_socket_dir(&config.socket_dir).map_err(|error| {
            let reason = error.to_string();
            match error {
                ProcessError::SocketPathInvalid { .. }
                | ProcessError::SocketPathTooLong { .. } => {
                    WarmPoolError::InvalidConfig { reason }
                }
                other => WarmPoolError::Process {
                    slot_id: None,
                    error: other,
                },
            }
        })?;
        let lease = RuntimeLease::acquire_in_dir(
            &config.root_dir,
            format!("fc-warm-pool:{}", config.pool_id),
        )
        .map_err(|error| match error {
            ProcessError::WriterLeaseHeld { path, holder } => {
                WarmPoolError::PoolOwned { path, holder }
            }
            other => WarmPoolError::Process {
                slot_id: None,
                error: other,
            },
        })?;
        let state_store = ProcessStateStore::in_dir(&config.root_dir);
        let (next_slot_seq, recovery) = recover_pool_state(&config, &state_store)?;
        let pool = Self {
            config,
            state_store,
            lease: Mutex::new(Some(lease)),
            replenish_lock: Mutex::new(()),
            inner: Mutex::new(PoolInner {
                closed: false,
                next_slot_seq,
                slots: BTreeMap::new(),
                records: BTreeMap::new(),
            }),
            initial_recovery: recovery,
        };
        {
            let inner = lock_unpoisoned(&pool.inner);
            pool.persist_inner(&inner)?;
        }
        Ok(pool)
    }

    pub fn config(&self) -> &WarmPoolConfig {
        &self.config
    }

    pub fn initial_recovery(&self) -> &PoolRecoveryReport {
        &self.initial_recovery
    }

    pub fn status(&self) -> WarmPoolStatus {
        let inner = lock_unpoisoned(&self.inner);
        let slots = inner
            .slots
            .values()
            .map(|slot| WarmSlotStatus {
                slot_id: slot.slot_id,
                shape: slot.shape.clone(),
                identity: slot.handle.identity,
                api_socket: slot.api_socket.clone(),
                slot_dir: slot.slot_dir.clone(),
                fifo_path: slot.fifo_path.clone(),
                guest_log: slot.guest_log.clone(),
                fc_log: slot.fc_log.clone(),
            })
            .collect();
        WarmPoolStatus {
            pool_id: self.config.pool_id.clone(),
            capacity: self.config.capacity,
            closed: inner.closed,
            next_slot_seq: inner.next_slot_seq,
            warming: inner.records.len().saturating_sub(inner.slots.len()),
            slots,
        }
    }

    /// Synchronously fill `shape` slots up to `target` ready slots. Calls
    /// are idempotent when at or above target. `target > capacity` or a
    /// total across shapes above capacity fails explicitly with
    /// [`WarmPoolError::Backpressure`].
    pub fn replenish(
        &self,
        shape: &WarmPoolShape,
        target: usize,
    ) -> Result<ReplenishReport, WarmPoolError> {
        shape.validate()?;
        let _replenish_guard = lock_unpoisoned(&self.replenish_lock);
        self.prune_internal()?;
        let need = {
            let inner = lock_unpoisoned(&self.inner);
            if inner.closed {
                return Err(WarmPoolError::Closed);
            }
            let existing = inner
                .slots
                .values()
                .filter(|slot| &slot.shape == shape)
                .count();
            let live_total = inner.records.len();
            if target <= existing {
                return Ok(ReplenishReport {
                    shape: shape.clone(),
                    requested: target,
                    spawned: 0,
                    live: existing,
                    total_live: live_total,
                    capacity: self.config.capacity,
                });
            }
            let need = target - existing;
            if target > self.config.capacity || live_total + need > self.config.capacity {
                return Err(WarmPoolError::Backpressure {
                    shape: Box::new(shape.clone()),
                    target,
                    capacity: self.config.capacity,
                    live: live_total,
                });
            }
            need
        };
        let mut spawned = 0usize;
        for _ in 0..need {
            let slot_id = self.allocate_slot_id()?;
            let slot = self.spawn_warm_slot(shape, slot_id)?;
            let mut inner = lock_unpoisoned(&self.inner);
            if inner.closed {
                drop(inner);
                cleanup_pool_slot(slot, &self.config)?;
                return Err(WarmPoolError::Closed);
            }
            inner.slots.insert(slot_id, slot);
            spawned += 1;
        }
        let inner = lock_unpoisoned(&self.inner);
        let live = inner
            .slots
            .values()
            .filter(|slot| &slot.shape == shape)
            .count();
        Ok(ReplenishReport {
            shape: shape.clone(),
            requested: target,
            spawned,
            live,
            total_live: inner.records.len(),
            capacity: self.config.capacity,
        })
    }

    /// One-shot claim of a live warm slot whose shape exactly matches
    /// `shape`. On success the slot is removed from the pool and its
    /// persisted record is deleted before returning ownership of its
    /// [`ProcessSupervisor`] and [`ProcessHandle`] inside a
    /// [`ClaimedFcSlot`]. Dead slots are pruned and never handed out.
    pub fn claim(&self, shape: &WarmPoolShape) -> Result<ClaimedFcSlot, WarmPoolError> {
        shape.validate()?;
        let mut had_matching_dead = false;
        loop {
            let mut dead_slots: Vec<PoolSlot> = Vec::new();
            let mut candidate: Option<PoolSlot> = None;
            let mut persist_error: Option<WarmPoolError> = None;
            let mut exhaustion: Option<WarmPoolError> = None;
            {
                let mut inner = lock_unpoisoned(&self.inner);
                if inner.closed {
                    return Err(WarmPoolError::Closed);
                }
                let ids: Vec<u64> = inner.slots.keys().copied().collect();
                let mut dead_ids = Vec::new();
                for id in ids {
                    let alive = {
                        let slot = inner
                            .slots
                            .get_mut(&id)
                            .expect("slot id collected from live map");
                        slot_is_alive(slot).map_err(|error| WarmPoolError::Process {
                            slot_id: Some(id),
                            error,
                        })?
                    };
                    if !alive {
                        dead_ids.push(id);
                    }
                }
                if !dead_ids.is_empty() {
                    for id in dead_ids {
                        if let Some(slot) = inner.slots.remove(&id) {
                            if slot.shape == *shape {
                                had_matching_dead = true;
                            }
                            dead_slots.push(slot);
                        }
                        if let Some(record) = inner.records.remove(&id) {
                            if record.shape == *shape {
                                had_matching_dead = true;
                            }
                        }
                    }
                    if let Err(error) = self.persist_inner(&inner) {
                        persist_error = Some(error);
                    }
                }
                if persist_error.is_none() {
                    let matching_id = inner
                        .slots
                        .iter()
                        .find(|(_, slot)| slot.shape == *shape)
                        .map(|(id, _)| *id);
                    if let Some(id) = matching_id {
                        if let Some(slot) = inner.slots.remove(&id) {
                            inner.records.remove(&id);
                            if let Err(error) = self.persist_inner(&inner) {
                                persist_error = Some(error);
                            }
                            candidate = Some(slot);
                        }
                    }
                }
                if candidate.is_none() && persist_error.is_none() {
                    let live_total = inner.slots.len();
                    exhaustion = if had_matching_dead || live_total == 0 {
                        Some(WarmPoolError::Exhausted {
                            shape: Box::new(shape.clone()),
                            capacity: self.config.capacity,
                            live: live_total,
                        })
                    } else {
                        let available: Vec<WarmPoolShape> = inner
                            .slots
                            .values()
                            .map(|slot| slot.shape.clone())
                            .collect::<BTreeSet<_>>()
                            .into_iter()
                            .collect();
                        Some(WarmPoolError::WrongShape {
                            requested: Box::new(shape.clone()),
                            available,
                        })
                    };
                }
            }
            let mut cleanup_error: Option<WarmPoolError> = None;
            for slot in dead_slots {
                if let Err(error) = cleanup_pool_slot(slot, &self.config) {
                    cleanup_error.get_or_insert(error);
                }
            }
            if let Some(error) = persist_error {
                if let Some(slot) = candidate {
                    let _ = cleanup_pool_slot(slot, &self.config);
                }
                return Err(error);
            }
            if let Some(error) = cleanup_error {
                return Err(error);
            }
            if let Some(slot) = candidate {
                if warm_api_ready(&slot.api_socket, CLAIM_PROBE_TIMEOUT_MS) {
                    return Ok(ClaimedFcSlot::from_pool_slot(slot));
                }
                cleanup_pool_slot(slot, &self.config)?;
                had_matching_dead = true;
                continue;
            }
            if let Some(error) = exhaustion {
                return Err(error);
            }
        }
    }

    /// Explicit cold fallback: synchronously spawn one fresh pre-boot slot
    /// of `shape` and hand ownership to the caller without placing it in the
    /// warm pool or consuming warm capacity. On any failure the slot is
    /// killed, reaped and cleaned before returning.
    pub fn spawn_cold(&self, shape: &WarmPoolShape) -> Result<ClaimedFcSlot, WarmPoolError> {
        shape.validate()?;
        let _replenish_guard = lock_unpoisoned(&self.replenish_lock);
        {
            let inner = lock_unpoisoned(&self.inner);
            if inner.closed {
                return Err(WarmPoolError::Closed);
            }
        }
        let slot_id = self.allocate_slot_id()?;
        let slot = self.spawn_warm_slot(shape, slot_id)?;
        {
            let mut inner = lock_unpoisoned(&self.inner);
            inner.records.remove(&slot_id);
            if let Err(error) = self.persist_inner(&inner) {
                drop(inner);
                let _ = cleanup_pool_slot(slot, &self.config);
                return Err(error);
            }
        }
        Ok(ClaimedFcSlot::from_pool_slot(slot))
    }

    /// Reap and remove dead warm slots. Returns the removed slot identities.
    pub fn prune(&self) -> Result<PruneReport, WarmPoolError> {
        self.prune_internal()
    }

    /// Stop all warm slots, remove their files and persisted records, keep
    /// only the monotonic slot sequence in the state cache, and release the
    /// pool lease. Idempotent; never touches a claimed slot.
    pub fn close(&self) -> Result<CloseReport, WarmPoolError> {
        let _replenish_guard = lock_unpoisoned(&self.replenish_lock);
        let (slots, persist_result) = {
            let mut inner = lock_unpoisoned(&self.inner);
            if inner.closed {
                return Ok(CloseReport {
                    already_closed: true,
                    slots_closed: 0,
                });
            }
            inner.closed = true;
            let slots: Vec<PoolSlot> = std::mem::take(&mut inner.slots).into_values().collect();
            inner.records.clear();
            let persist_result = self.persist_inner(&inner);
            (slots, persist_result)
        };
        let mut failures = Vec::new();
        let mut slots_closed = 0usize;
        for slot in slots {
            let slot_id = slot.slot_id;
            match stop_pool_slot(slot, &self.config) {
                Ok(_) => slots_closed += 1,
                Err(error) => failures.push(format!("slot {slot_id}: {error}")),
            }
        }
        if let Err(error) = persist_result {
            failures.push(error.to_string());
        }
        if let Some(lease) = lock_unpoisoned(&self.lease).take() {
            if let Err(error) = lease.release() {
                failures.push(error.to_string());
            }
        }
        if !failures.is_empty() {
            return Err(WarmPoolError::CleanupIncomplete { failures });
        }
        Ok(CloseReport {
            already_closed: false,
            slots_closed,
        })
    }

    fn allocate_slot_id(&self) -> Result<u64, WarmPoolError> {
        let mut inner = lock_unpoisoned(&self.inner);
        if inner.closed {
            return Err(WarmPoolError::Closed);
        }
        let id = inner.next_slot_seq;
        let next = id
            .checked_add(1)
            .ok_or_else(|| WarmPoolError::InvalidConfig {
                reason: "slot sequence overflow".into(),
            })?;
        inner.next_slot_seq = next;
        if let Err(error) = self.persist_inner(&inner) {
            inner.next_slot_seq = id;
            return Err(error);
        }
        Ok(id)
    }

    fn prune_internal(&self) -> Result<PruneReport, WarmPoolError> {
        let mut dead = Vec::new();
        let mut persist_result = Ok(());
        {
            let mut inner = lock_unpoisoned(&self.inner);
            if inner.closed {
                return Err(WarmPoolError::Closed);
            }
            let ids: Vec<u64> = inner.slots.keys().copied().collect();
            let mut dead_ids = Vec::new();
            for id in ids {
                let slot = inner
                    .slots
                    .get_mut(&id)
                    .expect("slot id collected from live map");
                if !slot_is_alive(slot).map_err(|error| WarmPoolError::Process {
                    slot_id: Some(id),
                    error,
                })? {
                    dead_ids.push(id);
                }
            }
            if !dead_ids.is_empty() {
                for id in dead_ids {
                    if let Some(slot) = inner.slots.remove(&id) {
                        dead.push(slot);
                    }
                    inner.records.remove(&id);
                }
                persist_result = self.persist_inner(&inner);
            }
        }
        let removed: Vec<PrunedWarmSlot> = dead.iter().map(PoolSlot::summary).collect();
        let mut failures = Vec::new();
        for slot in dead {
            if let Err(error) = cleanup_pool_slot(slot, &self.config) {
                failures.push(error.to_string());
            }
        }
        persist_result?;
        if !failures.is_empty() {
            return Err(WarmPoolError::CleanupIncomplete { failures });
        }
        Ok(PruneReport { removed })
    }

    fn spawn_warm_slot(
        &self,
        shape: &WarmPoolShape,
        slot_id: u64,
    ) -> Result<PoolSlot, WarmPoolError> {
        let slot_dir = slot_dir_for(&self.config.root_dir, slot_id);
        let api_socket = slot_api_socket_path(&self.config, slot_id)?;
        let fifo_path = slot_dir.join(WARM_SLOT_FIFO_FILE);
        let guest_log = slot_dir.join(WARM_SLOT_GUEST_LOG_FILE);
        let fc_log = slot_dir.join(WARM_SLOT_FIRECRACKER_LOG_FILE);
        fs::create_dir_all(&slot_dir).map_err(|error| WarmPoolError::Io {
            path: slot_dir.display().to_string(),
            reason: format!("create slot dir: {error}"),
        })?;
        fs::set_permissions(&slot_dir, fs::Permissions::from_mode(0o700)).map_err(|error| {
            WarmPoolError::Io {
                path: slot_dir.display().to_string(),
                reason: format!("chmod slot dir 0700: {error}"),
            }
        })?;
        match probe_unix_socket(&api_socket).map_err(|error| WarmPoolError::Io {
            path: api_socket.display().to_string(),
            reason: error.to_string(),
        })? {
            SocketProbe::Absent => {}
            SocketProbe::Stale => {
                fs::remove_file(&api_socket).map_err(|error| WarmPoolError::Io {
                    path: api_socket.display().to_string(),
                    reason: format!("remove stale socket: {error}"),
                })?;
            }
            SocketProbe::Live => {
                return Err(WarmPoolError::OrphanCleanup {
                    slot_id: Some(slot_id),
                    pid: None,
                    reason: format!("API socket {} is already live", api_socket.display()),
                });
            }
            SocketProbe::NotSocket { reason } => {
                return Err(WarmPoolError::Io {
                    path: api_socket.display().to_string(),
                    reason: format!("expected Unix socket: {reason}"),
                });
            }
        }
        ensure_fifo(&fifo_path).map_err(|error| WarmPoolError::Io {
            path: fifo_path.display().to_string(),
            reason: error.to_string(),
        })?;
        let fifo = open_fifo_nonblocking(&fifo_path).map_err(|error| WarmPoolError::Io {
            path: fifo_path.display().to_string(),
            reason: error.to_string(),
        })?;
        let spec = warm_fc_process_spec(
            shape,
            &self.config.pool_id,
            slot_id,
            &slot_dir,
            &api_socket,
            &fifo,
        );
        let mut supervisor = ProcessSupervisor::new();
        let handle = match supervisor.spawn(&spec) {
            Ok(handle) => handle,
            Err(error) => {
                let _ = cleanup_slot_files(
                    &self.config.root_dir,
                    Some(slot_id),
                    &slot_dir,
                    &api_socket,
                    &fifo_path,
                    true,
                    self.config.kill_grace_ms,
                );
                return Err(WarmPoolError::Process {
                    slot_id: Some(slot_id),
                    error,
                });
            }
        };
        let record = SlotRecord {
            status: ProcessStateStatus::Starting,
            identity: Some(handle.identity),
            shape: shape.clone(),
            slot_dir: slot_dir.clone(),
            api_socket: api_socket.clone(),
            fifo_path: fifo_path.clone(),
            guest_log: guest_log.clone(),
            fc_log: fc_log.clone(),
        };
        {
            let mut inner = lock_unpoisoned(&self.inner);
            inner.records.insert(slot_id, record);
            if let Err(error) = self.persist_inner(&inner) {
                inner.records.remove(&slot_id);
                drop(inner);
                let _ = supervisor.kill(handle, self.config.kill_grace_ms);
                let _ = cleanup_slot_files(
                    &self.config.root_dir,
                    Some(slot_id),
                    &slot_dir,
                    &api_socket,
                    &fifo_path,
                    true,
                    self.config.kill_grace_ms,
                );
                return Err(error);
            }
        }
        let policy = ReadyPolicy::new(self.config.ready_timeout_ms, "firecracker-warm-ready")
            .with_poll_interval_ms(self.config.poll_interval_ms);
        let probe_socket = api_socket.clone();
        let ready_result = supervisor.wait_ready_with(handle, &policy, move |_| {
            warm_api_ready(&probe_socket, READY_PROBE_TIMEOUT_MS)
        });
        if let Err(error) = ready_result {
            let mapped = map_ready_error(slot_id, error);
            let _ = supervisor.kill(handle, self.config.kill_grace_ms);
            let record_result = {
                let mut inner = lock_unpoisoned(&self.inner);
                inner.records.remove(&slot_id);
                self.persist_inner(&inner)
            };
            let files_result = cleanup_slot_files(
                &self.config.root_dir,
                Some(slot_id),
                &slot_dir,
                &api_socket,
                &fifo_path,
                true,
                self.config.kill_grace_ms,
            );
            drop(supervisor);
            record_result?;
            files_result?;
            return Err(mapped);
        }
        {
            let mut inner = lock_unpoisoned(&self.inner);
            let Some(record) = inner.records.get_mut(&slot_id) else {
                drop(inner);
                let _ = supervisor.kill(handle, self.config.kill_grace_ms);
                let _ = cleanup_slot_files(
                    &self.config.root_dir,
                    Some(slot_id),
                    &slot_dir,
                    &api_socket,
                    &fifo_path,
                    true,
                    self.config.kill_grace_ms,
                );
                return Err(WarmPoolError::OrphanCleanup {
                    slot_id: Some(slot_id),
                    pid: Some(handle.identity.pid),
                    reason: "slot record vanished during readiness".into(),
                });
            };
            record.status = ProcessStateStatus::Running;
            if let Err(error) = self.persist_inner(&inner) {
                inner.records.remove(&slot_id);
                drop(inner);
                let _ = supervisor.kill(handle, self.config.kill_grace_ms);
                let _ = cleanup_slot_files(
                    &self.config.root_dir,
                    Some(slot_id),
                    &slot_dir,
                    &api_socket,
                    &fifo_path,
                    true,
                    self.config.kill_grace_ms,
                );
                return Err(error);
            }
        }
        Ok(PoolSlot {
            slot_id,
            shape: shape.clone(),
            slot_dir,
            api_socket,
            fifo_path,
            guest_log,
            fc_log,
            fifo,
            supervisor,
            handle,
        })
    }

    fn slot_state_record(&self, inner: &PoolInner) -> Result<ProcessStateRecord, WarmPoolError> {
        let mut record = ProcessStateRecord::new(pool_state_sandbox_id(&self.config.pool_id));
        let cache = PoolStateCache {
            format: POOL_STATE_CACHE_FORMAT,
            pool_id: self.config.pool_id.clone(),
            next_slot_seq: inner.next_slot_seq,
        };
        record.cache = Some(serde_json::to_value(&cache).map_err(|error| {
            WarmPoolError::StateIo {
                path: self.state_store.path().display().to_string(),
                reason: format!("serialize cache: {error}"),
            }
        })?);
        for (slot_id, slot) in &inner.records {
            let extra = SlotStateExtra {
                format: SLOT_EXTRA_FORMAT,
                slot_id: *slot_id,
                slot_dir: slot.slot_dir.clone(),
                fifo: slot.fifo_path.clone(),
                guest_log: slot.guest_log.clone(),
                fc_log: slot.fc_log.clone(),
            };
            let mut process = ProcessRecord::new(
                slot_process_key(*slot_id),
                WARM_SLOT_ROLE,
                slot.status,
            )
            .with_socket(slot.api_socket.clone())
            .with_extra(serde_json::to_value(&extra).map_err(|error| {
                WarmPoolError::StateIo {
                    path: self.state_store.path().display().to_string(),
                    reason: format!("serialize slot extra: {error}"),
                }
            })?);
            if let Some(identity) = slot.identity {
                process = process.with_identity(identity);
            }
            record.push_process(process);
        }
        record.touch();
        Ok(record)
    }

    fn persist_inner(&self, inner: &PoolInner) -> Result<(), WarmPoolError> {
        let record = self.slot_state_record(inner)?;
        self.state_store
            .write(&record)
            .map_err(|error| WarmPoolError::StateIo {
                path: self.state_store.path().display().to_string(),
                reason: error.to_string(),
            })
    }
}

impl fmt::Debug for FcWarmPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FcWarmPool")
            .field("config", &self.config)
            .field("initial_recovery", &self.initial_recovery)
            .finish_non_exhaustive()
    }
}

impl Drop for FcWarmPool {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

// ---------------------------------------------------------------------------
// Claimed slot ownership transfer
// ---------------------------------------------------------------------------

/// The claimed slot's transferred ownership and paths, returned by
/// [`ClaimedFcSlot::into_parts`] for Runtime integration.
pub struct ClaimedFcSlotParts {
    pub slot_id: u64,
    pub shape: WarmPoolShape,
    pub slot_dir: PathBuf,
    pub api_socket: PathBuf,
    pub fifo_path: PathBuf,
    pub guest_log: PathBuf,
    pub fc_log: PathBuf,
    pub fifo: Option<File>,
    pub supervisor: ProcessSupervisor,
    pub handle: ProcessHandle,
}

/// Sole owner of one claimed pre-boot Firecracker slot. Moving the slot out
/// of the pool transfers the [`ProcessSupervisor`] and its [`ProcessHandle`]
/// together (pidfd, `/proc` identity, process group). There is no recycle
/// path: a claimed slot can never re-enter the pool. Dropping the slot drops
/// the supervisor, whose `Drop` is the safety net that kills/reaps the child
/// and its owned process group.
pub struct ClaimedFcSlot {
    slot_id: u64,
    shape: WarmPoolShape,
    slot_dir: PathBuf,
    api_socket: PathBuf,
    fifo_path: PathBuf,
    guest_log: PathBuf,
    fc_log: PathBuf,
    fifo: Option<File>,
    supervisor: ProcessSupervisor,
    handle: ProcessHandle,
}

impl fmt::Debug for ClaimedFcSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClaimedFcSlot")
            .field("slot_id", &self.slot_id)
            .field("shape", &self.shape)
            .field("identity", &self.handle.identity)
            .field("slot_dir", &self.slot_dir)
            .field("api_socket", &self.api_socket)
            .finish_non_exhaustive()
    }
}

impl ClaimedFcSlot {
    fn from_pool_slot(slot: PoolSlot) -> Self {
        Self {
            slot_id: slot.slot_id,
            shape: slot.shape,
            slot_dir: slot.slot_dir,
            api_socket: slot.api_socket,
            fifo_path: slot.fifo_path,
            guest_log: slot.guest_log,
            fc_log: slot.fc_log,
            fifo: Some(slot.fifo),
            supervisor: slot.supervisor,
            handle: slot.handle,
        }
    }

    pub fn slot_id(&self) -> u64 {
        self.slot_id
    }

    pub fn shape(&self) -> &WarmPoolShape {
        &self.shape
    }

    pub fn slot_dir(&self) -> &Path {
        &self.slot_dir
    }

    pub fn api_socket(&self) -> &Path {
        &self.api_socket
    }

    pub fn fifo_path(&self) -> &Path {
        &self.fifo_path
    }

    pub fn guest_log(&self) -> &Path {
        &self.guest_log
    }

    pub fn fc_log(&self) -> &Path {
        &self.fc_log
    }

    pub fn identity(&self) -> ProcessIdentity {
        self.handle.identity
    }

    pub fn process_handle(&self) -> ProcessHandle {
        self.handle
    }

    pub fn supervisor(&self) -> &ProcessSupervisor {
        &self.supervisor
    }

    pub fn supervisor_mut(&mut self) -> &mut ProcessSupervisor {
        &mut self.supervisor
    }

    pub fn fifo_file(&self) -> Option<&File> {
        self.fifo.as_ref()
    }

    pub fn take_fifo(&mut self) -> Option<File> {
        self.fifo.take()
    }

    /// Verify the claimed Firecracker is still running and its API socket is
    /// present. Reaps (without killing) an already-exited child.
    pub fn ensure_alive(&mut self) -> Result<(), WarmPoolError> {
        if let Some(exit) = self
            .supervisor
            .reap(self.handle)
            .map_err(|error| WarmPoolError::Process {
                slot_id: Some(self.slot_id),
                error,
            })?
        {
            return Err(WarmPoolError::SlotDied {
                slot_id: self.slot_id,
                reason: format!("exited with status {}", exit.status_code()),
            });
        }
        match observe_process(&self.handle.identity).map_err(|error| {
            WarmPoolError::Process {
                slot_id: Some(self.slot_id),
                error,
            }
        })? {
            ProcessObservation::Running { .. } if is_socket_file(&self.api_socket) => Ok(()),
            other => Err(WarmPoolError::SlotDied {
                slot_id: self.slot_id,
                reason: format!("unexpected slot state {other:?}"),
            }),
        }
    }

    pub fn stop(&mut self, policy: &StopPolicy) -> Result<StopOutcome, WarmPoolError> {
        self.supervisor
            .stop(self.handle, policy)
            .map_err(|error| WarmPoolError::Process {
                slot_id: Some(self.slot_id),
                error,
            })
    }

    pub fn kill(&mut self, kill_grace_ms: u64) -> Result<StopOutcome, WarmPoolError> {
        self.supervisor
            .kill(self.handle, kill_grace_ms)
            .map_err(|error| WarmPoolError::Process {
                slot_id: Some(self.slot_id),
                error,
            })
    }

    pub fn wait_exit(&mut self, timeout: Duration) -> Result<Option<ExitInfo>, WarmPoolError> {
        self.supervisor
            .wait_exit(self.handle, timeout)
            .map_err(|error| WarmPoolError::Process {
                slot_id: Some(self.slot_id),
                error,
            })
    }

    /// Remove the claimed slot's API socket and FIFO after the process has
    /// been stopped. The slot directory and logs remain caller-owned.
    pub fn cleanup_runtime_files(&self) -> Result<(), WarmPoolError> {
        cleanup_socket_and_fifo(
            Some(self.slot_id),
            &self.api_socket,
            &self.fifo_path,
            CLAIMED_CLEANUP_WAIT_MS,
        )?;
        Ok(())
    }

    /// Transfer the slot's owned process supervision and paths to the
    /// caller's Runtime structures.
    pub fn into_parts(self) -> ClaimedFcSlotParts {
        ClaimedFcSlotParts {
            slot_id: self.slot_id,
            shape: self.shape,
            slot_dir: self.slot_dir,
            api_socket: self.api_socket,
            fifo_path: self.fifo_path,
            guest_log: self.guest_log,
            fc_log: self.fc_log,
            fifo: self.fifo,
            supervisor: self.supervisor,
            handle: self.handle,
        }
    }
}

// ---------------------------------------------------------------------------
// Process specs, readiness and cleanup helpers
// ---------------------------------------------------------------------------

fn warm_fc_process_spec(
    shape: &WarmPoolShape,
    pool_id: &str,
    slot_id: u64,
    slot_dir: &Path,
    api_socket: &Path,
    fifo: &File,
) -> ProcessSpec {
    ProcessSpec::new(&shape.firecracker_binary)
        .arg("--api-sock")
        .arg(api_socket)
        .arg("--id")
        .arg(format!("avfs-{pool_id}-{slot_id}"))
        .current_dir(slot_dir)
        .stdin(StdioSpec::Fd(fifo.as_raw_fd()))
        .stdout(StdioSpec::File(slot_dir.join(WARM_SLOT_GUEST_LOG_FILE)))
        .stderr(StdioSpec::File(slot_dir.join(WARM_SLOT_FIRECRACKER_LOG_FILE)))
        .env_remove(MEMSERVE_SOCK_ENV)
        .own_process_group(true)
}

/// Ready means the API socket exists and answers `GET /version` with a
/// Firecracker version JSON body within `timeout_ms`; no boot/device config
/// is ever sent.
fn warm_api_ready(api_socket: &Path, timeout_ms: u64) -> bool {
    if !is_socket_file(api_socket) {
        return false;
    }
    let Ok(response) = unix_http_request(
        api_socket,
        "GET",
        "/version",
        None,
        timeout_ms.max(1),
    ) else {
        return false;
    };
    if response.status != 200 {
        return false;
    }
    serde_json::from_str::<serde_json::Value>(&response.body)
        .ok()
        .and_then(|value| {
            value
                .get("firecracker_version")
                .and_then(serde_json::Value::as_str)
                .map(|version| !version.is_empty())
        })
        .unwrap_or(false)
}

fn map_ready_error(slot_id: u64, error: ProcessError) -> WarmPoolError {
    match error {
        ProcessError::ChildExited { status, .. } => WarmPoolError::ChildExited { slot_id, status },
        ProcessError::ReadyTimeout { timeout_ms, .. } => WarmPoolError::ReadyTimeout {
            slot_id,
            timeout_ms,
        },
        other => WarmPoolError::Process {
            slot_id: Some(slot_id),
            error: other,
        },
    }
}

fn slot_is_alive(slot: &mut PoolSlot) -> Result<bool, ProcessError> {
    if slot.supervisor.reap(slot.handle)?.is_some() {
        return Ok(false);
    }
    match observe_process(&slot.handle.identity)? {
        ProcessObservation::Running { .. } => Ok(is_socket_file(&slot.api_socket)),
        ProcessObservation::Zombie { .. }
        | ProcessObservation::Gone
        | ProcessObservation::PidReused { .. } => Ok(false),
    }
}

fn cleanup_pool_slot(
    mut slot: PoolSlot,
    config: &WarmPoolConfig,
) -> Result<SlotFileCleanup, WarmPoolError> {
    let slot_id = slot.slot_id;
    let kill_error = match slot.supervisor.kill(slot.handle, config.kill_grace_ms) {
        Ok(_) | Err(ProcessError::UnknownProcess { .. }) => None,
        Err(error) => Some(WarmPoolError::Process {
            slot_id: Some(slot_id),
            error,
        }),
    };
    let cleanup = cleanup_slot_files(
        &config.root_dir,
        Some(slot_id),
        &slot.slot_dir,
        &slot.api_socket,
        &slot.fifo_path,
        true,
        config.kill_grace_ms,
    );
    drop(slot);
    if let Some(error) = kill_error {
        return Err(error);
    }
    cleanup
}

fn stop_pool_slot(
    mut slot: PoolSlot,
    config: &WarmPoolConfig,
) -> Result<SlotFileCleanup, WarmPoolError> {
    let slot_id = slot.slot_id;
    let stop_error = match slot.supervisor.stop(slot.handle, &config.stop_policy()) {
        Ok(_) => None,
        Err(_stop_error) => match slot.supervisor.kill(slot.handle, config.kill_grace_ms) {
            Ok(_) => None,
            Err(error) => Some(WarmPoolError::Process {
                slot_id: Some(slot_id),
                error,
            }),
        },
    };
    let cleanup = cleanup_slot_files(
        &config.root_dir,
        Some(slot_id),
        &slot.slot_dir,
        &slot.api_socket,
        &slot.fifo_path,
        true,
        config.kill_grace_ms,
    );
    drop(slot);
    if let Some(error) = stop_error {
        return Err(error);
    }
    cleanup
}

fn cleanup_slot_files(
    root_dir: &Path,
    slot_id: Option<u64>,
    slot_dir: &Path,
    api_socket: &Path,
    fifo_path: &Path,
    remove_dir: bool,
    wait_ms: u64,
) -> Result<SlotFileCleanup, WarmPoolError> {
    let mut stats = cleanup_socket_and_fifo(slot_id, api_socket, fifo_path, wait_ms)?;
    if remove_dir {
        remove_owned_slot_dir(root_dir, slot_id, slot_dir)?;
        stats.dir_removed = true;
    }
    Ok(stats)
}

fn cleanup_socket_and_fifo(
    slot_id: Option<u64>,
    api_socket: &Path,
    fifo_path: &Path,
    wait_ms: u64,
) -> Result<SlotFileCleanup, WarmPoolError> {
    let mut stats = SlotFileCleanup::default();
    let deadline = Instant::now() + Duration::from_millis(wait_ms.max(1));
    loop {
        match probe_unix_socket(api_socket).map_err(|error| WarmPoolError::Io {
            path: api_socket.display().to_string(),
            reason: error.to_string(),
        })? {
            SocketProbe::Absent => break,
            SocketProbe::Stale => match fs::remove_file(api_socket) {
                Ok(()) => {
                    stats.socket_removed = true;
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) => {
                    return Err(WarmPoolError::Io {
                        path: api_socket.display().to_string(),
                        reason: format!("remove stale socket: {error}"),
                    })
                }
            },
            SocketProbe::Live => {
                if Instant::now() >= deadline {
                    return Err(WarmPoolError::OrphanCleanup {
                        slot_id,
                        pid: None,
                        reason: format!("API socket {} is still live", api_socket.display()),
                    });
                }
                std::thread::sleep(Duration::from_millis(CLEANUP_POLL_MS));
            }
            SocketProbe::NotSocket { reason } => {
                return Err(WarmPoolError::Io {
                    path: api_socket.display().to_string(),
                    reason: format!("expected Unix socket: {reason}"),
                })
            }
        }
    }
    match fs::symlink_metadata(fifo_path) {
        Ok(metadata) if metadata.file_type().is_fifo() => match fs::remove_file(fifo_path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(WarmPoolError::Io {
                    path: fifo_path.display().to_string(),
                    reason: format!("remove FIFO: {error}"),
                })
            }
        },
        Ok(_) => {
            return Err(WarmPoolError::Io {
                path: fifo_path.display().to_string(),
                reason: "refusing to remove non-FIFO path".into(),
            })
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(WarmPoolError::Io {
                path: fifo_path.display().to_string(),
                reason: format!("stat FIFO: {error}"),
            })
        }
    }
    Ok(stats)
}

fn remove_owned_slot_dir(
    root_dir: &Path,
    slot_id: Option<u64>,
    slot_dir: &Path,
) -> Result<(), WarmPoolError> {
    if !validate_owned_slot_dir(root_dir, slot_dir, slot_id) {
        return Err(WarmPoolError::OrphanCleanup {
            slot_id,
            pid: None,
            reason: format!("refusing to remove unowned slot directory {}", slot_dir.display()),
        });
    }
    match fs::symlink_metadata(slot_dir) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(WarmPoolError::OrphanCleanup {
                    slot_id,
                    pid: None,
                    reason: format!("slot directory {} is not a directory", slot_dir.display()),
                });
            }
            fs::remove_dir_all(slot_dir).map_err(|error| WarmPoolError::Io {
                path: slot_dir.display().to_string(),
                reason: format!("remove slot dir: {error}"),
            })?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(WarmPoolError::Io {
                path: slot_dir.display().to_string(),
                reason: format!("stat slot dir: {error}"),
            })
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Restart/orphan recovery
// ---------------------------------------------------------------------------

fn map_state_read_error(store: &ProcessStateStore, error: ProcessError) -> WarmPoolError {
    match error {
        ProcessError::StateCorrupt { path, reason } => {
            WarmPoolError::StateInvalid { path, reason }
        }
        ProcessError::StateUnsupportedVersion { path, version } => WarmPoolError::StateInvalid {
            path,
            reason: format!("unsupported process-state format {version}"),
        },
        other => WarmPoolError::StateIo {
            path: store.path().display().to_string(),
            reason: other.to_string(),
        },
    }
}

fn recover_pool_state(
    config: &WarmPoolConfig,
    state_store: &ProcessStateStore,
) -> Result<(u64, PoolRecoveryReport), WarmPoolError> {
    let mut report = PoolRecoveryReport::default();
    let mut next_slot_seq = 1u64;
    let recovered = recover_process(state_store)
        .map_err(|error| map_state_read_error(state_store, error))?;
    let state_path = state_store.path().display().to_string();
    let ProcessRecoveryReport { state, processes, .. } = recovered;
    match state {
        ProcessStateRecovery::NoState => {}
        ProcessStateRecovery::CorruptState { path, reason } => {
            return Err(WarmPoolError::StateInvalid {
                path: path.display().to_string(),
                reason,
            });
        }
        ProcessStateRecovery::Present { record } => {
            let expected_sandbox = pool_state_sandbox_id(&config.pool_id);
            if record.sandbox_id != expected_sandbox {
                return Err(WarmPoolError::StateInvalid {
                    path: state_path.clone(),
                    reason: format!(
                        "state belongs to {:?}, expected {:?}",
                        record.sandbox_id, expected_sandbox
                    ),
                });
            }
            if let Some(cache_value) = &record.cache {
                let cache: PoolStateCache =
                    serde_json::from_value(cache_value.clone()).map_err(|error| {
                        WarmPoolError::StateInvalid {
                            path: state_path.clone(),
                            reason: format!("invalid pool state cache: {error}"),
                        }
                    })?;
                if cache.format != POOL_STATE_CACHE_FORMAT {
                    return Err(WarmPoolError::StateInvalid {
                        path: state_path.clone(),
                        reason: format!("unsupported pool state cache format {}", cache.format),
                    });
                }
                if cache.pool_id != config.pool_id {
                    return Err(WarmPoolError::StateInvalid {
                        path: state_path.clone(),
                        reason: format!(
                            "state cache belongs to pool {:?}, expected {:?}",
                            cache.pool_id, config.pool_id
                        ),
                    });
                }
                next_slot_seq = next_slot_seq.max(cache.next_slot_seq);
            }
            report.records_recovered = processes.len();
            for process in processes {
                let (record, identity) = match process {
                    ProcessRecovery::Stopped { record } => {
                        report.already_gone += 1;
                        (record, None)
                    }
                    ProcessRecovery::Exited { record } => {
                        report.already_gone += 1;
                        (record, None)
                    }
                    ProcessRecovery::PidReused { record, .. } => {
                        report.pid_reused_untouched += 1;
                        (record, None)
                    }
                    ProcessRecovery::Alive { record, identity } => (record, Some(identity)),
                    ProcessRecovery::Zombie { record, identity } => (record, Some(identity)),
                };
                if record.role != WARM_SLOT_ROLE {
                    return Err(WarmPoolError::StateInvalid {
                        path: state_path.clone(),
                        reason: format!(
                            "unexpected process role {:?} for key {:?}",
                            record.role, record.key
                        ),
                    });
                }
                let key_id = parse_slot_id_from_key(&record.key).ok_or_else(|| {
                    WarmPoolError::StateInvalid {
                        path: state_path.clone(),
                        reason: format!("unexpected slot key {:?}", record.key),
                    }
                })?;
                let extra_value = record.extra.clone().ok_or_else(|| {
                    WarmPoolError::StateInvalid {
                        path: state_path.clone(),
                        reason: format!("slot {:?} has no extra state", record.key),
                    }
                })?;
                let extra: SlotStateExtra = serde_json::from_value(extra_value).map_err(|error| {
                    WarmPoolError::StateInvalid {
                        path: state_path.clone(),
                        reason: format!("invalid slot extra for {:?}: {error}", record.key),
                    }
                })?;
                if extra.format != SLOT_EXTRA_FORMAT || extra.slot_id != key_id {
                    return Err(WarmPoolError::StateInvalid {
                        path: state_path.clone(),
                        reason: format!("inconsistent slot extra for {:?}", record.key),
                    });
                }
                if !validate_owned_slot_dir(&config.root_dir, &extra.slot_dir, Some(extra.slot_id)) {
                    return Err(WarmPoolError::StateInvalid {
                        path: state_path.clone(),
                        reason: format!(
                            "slot {} directory {} is not owned by pool root {}",
                            extra.slot_id,
                            extra.slot_dir.display(),
                            config.root_dir.display()
                        ),
                    });
                }
                if extra.fifo != extra.slot_dir.join(WARM_SLOT_FIFO_FILE)
                    || extra.guest_log != extra.slot_dir.join(WARM_SLOT_GUEST_LOG_FILE)
                    || extra.fc_log != extra.slot_dir.join(WARM_SLOT_FIRECRACKER_LOG_FILE)
                {
                    return Err(WarmPoolError::StateInvalid {
                        path: state_path.clone(),
                        reason: format!("slot {} paths are inconsistent", extra.slot_id),
                    });
                }
                let expected_socket = slot_api_socket_path(config, extra.slot_id)?;
                let Some(recorded_socket) = record.socket.clone() else {
                    return Err(WarmPoolError::StateInvalid {
                        path: state_path.clone(),
                        reason: format!("slot {:?} has no recorded socket", record.key),
                    });
                };
                if recorded_socket != expected_socket {
                    return Err(WarmPoolError::StateInvalid {
                        path: state_path.clone(),
                        reason: format!(
                            "slot {} socket {} does not match derived {}",
                            extra.slot_id,
                            recorded_socket.display(),
                            expected_socket.display()
                        ),
                    });
                }
                if let Some(identity) = identity {
                    let outcome =
                        kill_orphan_identity(Some(extra.slot_id), &identity, config.kill_grace_ms)?;
                    match outcome {
                        OrphanOutcome::Killed => report.live_orphans_killed += 1,
                        OrphanOutcome::ZombieCleaned => report.zombies_cleaned += 1,
                        OrphanOutcome::AlreadyGone => report.already_gone += 1,
                        OrphanOutcome::PidReusedUntouched => report.pid_reused_untouched += 1,
                    }
                }
                let cleanup = cleanup_slot_files(
                    &config.root_dir,
                    Some(extra.slot_id),
                    &extra.slot_dir,
                    &recorded_socket,
                    &extra.fifo,
                    true,
                    config.kill_grace_ms,
                )?;
                report.stale_sockets_removed += usize::from(cleanup.socket_removed);
                report.stale_slot_dirs_removed += usize::from(cleanup.dir_removed);
                next_slot_seq = next_slot_seq.max(extra.slot_id.saturating_add(1));
            }
        }
    }
    // Sweep unrecorded leftover slot directories (for example a crash between
    // mkdir/spawn and the first process-state write). A live socket with no
    // recorded identity fails closed instead of being deleted or ignored.
    let entries = fs::read_dir(&config.root_dir).map_err(|error| WarmPoolError::Io {
        path: config.root_dir.display().to_string(),
        reason: format!("scan pool root: {error}"),
    })?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(rest) = name.strip_prefix(SLOT_DIR_PREFIX) else {
            continue;
        };
        let Ok(slot_id) = rest.parse::<u64>() else {
            continue;
        };
        if slot_id.to_string() != rest {
            continue;
        }
        let slot_dir = config.root_dir.join(name);
        match fs::symlink_metadata(&slot_dir) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(WarmPoolError::Io {
                    path: slot_dir.display().to_string(),
                    reason: format!("stat leftover slot dir: {error}"),
                })
            }
        }
        let api_socket = slot_api_socket_path(config, slot_id)?;
        if matches!(
            probe_unix_socket(&api_socket).map_err(|error| WarmPoolError::Io {
                path: api_socket.display().to_string(),
                reason: error.to_string(),
            })?,
            SocketProbe::Live
        ) {
            return Err(WarmPoolError::OrphanCleanup {
                slot_id: Some(slot_id),
                pid: None,
                reason: format!(
                    "unrecorded live API socket {} needs manual inspection",
                    api_socket.display()
                ),
            });
        }
        let fifo = slot_dir.join(WARM_SLOT_FIFO_FILE);
        let cleanup = cleanup_slot_files(
            &config.root_dir,
            Some(slot_id),
            &slot_dir,
            &api_socket,
            &fifo,
            true,
            config.kill_grace_ms,
        )?;
        report.stale_sockets_removed += usize::from(cleanup.socket_removed);
        report.stale_slot_dirs_removed += usize::from(cleanup.dir_removed);
        next_slot_seq = next_slot_seq.max(slot_id.saturating_add(1));
    }
    next_slot_seq = next_slot_seq.max(1);
    report.next_slot_seq = next_slot_seq;
    Ok((next_slot_seq, report))
}

enum OrphanOutcome {
    Killed,
    ZombieCleaned,
    AlreadyGone,
    PidReusedUntouched,
}

fn kill_orphan_identity(
    slot_id: Option<u64>,
    identity: &ProcessIdentity,
    kill_grace_ms: u64,
) -> Result<OrphanOutcome, WarmPoolError> {
    let deadline = Instant::now() + Duration::from_millis(kill_grace_ms.max(1));
    match observe_process(identity).map_err(|error| WarmPoolError::OrphanCleanup {
        slot_id,
        pid: Some(identity.pid),
        reason: error.to_string(),
    })? {
        ProcessObservation::Gone => Ok(OrphanOutcome::AlreadyGone),
        ProcessObservation::PidReused { .. } => Ok(OrphanOutcome::PidReusedUntouched),
        ProcessObservation::Zombie { .. } => {
            if proc_pgrp(identity.pid) == Some(identity.pid) {
                cleanup_orphan_group(slot_id, identity, deadline)?;
            }
            Ok(OrphanOutcome::ZombieCleaned)
        }
        ProcessObservation::Running { .. } => {
            let pidfd = match open_verified_pidfd(identity) {
                Ok(pidfd) => pidfd,
                Err(ProcessError::ProcUnavailable { .. } | ProcessError::PidReused { .. }) => {
                    return match observe_process(identity).map_err(|error| {
                        WarmPoolError::OrphanCleanup {
                            slot_id,
                            pid: Some(identity.pid),
                            reason: error.to_string(),
                        }
                    })? {
                        ProcessObservation::Gone => Ok(OrphanOutcome::AlreadyGone),
                        ProcessObservation::PidReused { .. } => {
                            Ok(OrphanOutcome::PidReusedUntouched)
                        }
                        ProcessObservation::Zombie { .. } => {
                            Ok(OrphanOutcome::ZombieCleaned)
                        }
                        ProcessObservation::Running { .. } => Err(WarmPoolError::OrphanCleanup {
                            slot_id,
                            pid: Some(identity.pid),
                            reason: "process still running after identity race".into(),
                        }),
                    };
                }
                Err(error) => {
                    return Err(WarmPoolError::OrphanCleanup {
                        slot_id,
                        pid: Some(identity.pid),
                        reason: error.to_string(),
                    })
                }
            };
            let own_group = proc_pgrp(identity.pid) == Some(identity.pid);
            if own_group {
                // SAFETY: negative pid targets the verified process group.
                let _ = unsafe { libc::kill(-(identity.pid as libc::pid_t), libc::SIGKILL) };
            }
            send_pidfd_signal(slot_id, identity.pid, &pidfd, libc::SIGKILL)?;
            loop {
                match observe_process(identity).map_err(|error| WarmPoolError::OrphanCleanup {
                    slot_id,
                    pid: Some(identity.pid),
                    reason: error.to_string(),
                })? {
                    ProcessObservation::Gone
                    | ProcessObservation::PidReused { .. }
                    | ProcessObservation::Zombie { .. } => break,
                    ProcessObservation::Running { .. } => {
                        if Instant::now() >= deadline {
                            return Err(WarmPoolError::OrphanCleanup {
                                slot_id,
                                pid: Some(identity.pid),
                                reason: "process still running after SIGKILL".into(),
                            });
                        }
                        std::thread::sleep(Duration::from_millis(CLEANUP_POLL_MS));
                    }
                }
            }
            if own_group {
                cleanup_orphan_group(slot_id, identity, deadline)?;
            }
            Ok(OrphanOutcome::Killed)
        }
    }
}

fn send_pidfd_signal(
    slot_id: Option<u64>,
    pid: u32,
    pidfd: &OwnedFd,
    signal: i32,
) -> Result<(), WarmPoolError> {
    // SAFETY: pidfd is an open pidfd for the verified process.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        )
    };
    if rc < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        return Err(WarmPoolError::OrphanCleanup {
            slot_id,
            pid: Some(pid),
            reason: format!("pidfd_send_signal({signal}): {error}"),
        });
    }
    Ok(())
}

fn cleanup_orphan_group(
    slot_id: Option<u64>,
    identity: &ProcessIdentity,
    deadline: Instant,
) -> Result<(), WarmPoolError> {
    loop {
        if !group_has_live_other_members(identity.pid, identity.pid).map_err(|error| {
            WarmPoolError::OrphanCleanup {
                slot_id,
                pid: Some(identity.pid),
                reason: error.to_string(),
            }
        })? {
            return Ok(());
        }
        // SAFETY: pgid equals the verified leader pid while the identity is
        // pinned by /proc (alive or unreaped zombie); no reused pid is ever
        // signalled.
        let rc = unsafe { libc::kill(-(identity.pid as libc::pid_t), libc::SIGKILL) };
        if rc != 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(());
            }
            if error.raw_os_error() != Some(libc::EPERM) {
                return Err(WarmPoolError::OrphanCleanup {
                    slot_id,
                    pid: Some(identity.pid),
                    reason: format!("kill(-{}, SIGKILL): {error}", identity.pid),
                });
            }
        }
        if !group_has_live_other_members(identity.pid, identity.pid).map_err(|error| {
            WarmPoolError::OrphanCleanup {
                slot_id,
                pid: Some(identity.pid),
                reason: error.to_string(),
            }
        })? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(WarmPoolError::OrphanCleanup {
                slot_id,
                pid: Some(identity.pid),
                reason: format!("process group {} still alive", identity.pid),
            });
        }
        std::thread::sleep(Duration::from_millis(CLEANUP_POLL_MS));
    }
}

fn group_has_live_other_members(pgid: u32, exclude_pid: u32) -> io::Result<bool> {
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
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
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
        if fields.len() < 3 {
            continue;
        }
        let state = fields[0].chars().next().unwrap_or('X');
        if matches!(state, 'Z' | 'X' | 'x') {
            continue;
        }
        if fields[2].parse::<u32>().ok() == Some(pgid) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn proc_pgrp(pid: u32) -> Option<u32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
    fields.get(2).and_then(|value| value.parse::<u32>().ok())
}
