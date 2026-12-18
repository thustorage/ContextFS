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
//!   killed by verified `(pid, start_time_ticks)` identity, their process
//!   group members are signalled individually through verified pidfds (never
//!   a numeric `kill(-pgid)`), PID-reused records are never signalled, and
//!   stale sockets/FIFOs/slot directories are removed. The rebuildable cache
//!   reuses the existing [`ProcessStateStore`] JSON format.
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
//! - [`FcWarmPool::close`] (also run by `Drop`) stops remaining slots one at
//!   a time with the configured TERM→KILL escalation and owned process group
//!   cleanup, removes sockets/FIFOs/slot directories, and only then removes
//!   and persists each slot record. A crash anywhere in close therefore
//!   leaves every not-yet-cleaned slot's identity persisted for restart
//!   recovery. The final state cache keeps the monotonic slot sequence, and
//!   the pool lease is released last. `close` never touches an already-claimed
//!   slot.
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
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::sandbox_runtime::sandbox_runtime_fc::{ensure_fifo, open_fifo_nonblocking};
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
const CLAIM_PROBE_TIMEOUT_MS: u64 = 250;
const MAX_READY_RESPONSE_BYTES: usize = 4096;
const READY_READ_CHUNK_BYTES: usize = 256;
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
    /// A claim completion handoff named a slot whose retained pool record is
    /// absent or no longer owned by that claimed identity.
    ClaimNotHeld {
        slot_id: u64,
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
            WarmPoolError::ClaimNotHeld { slot_id } => write!(
                f,
                "claimed warm slot {slot_id} has no retained claim record to complete"
            ),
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
    /// Persisted records for warm/spawning slots *and* retained claim
    /// handoffs until `complete_claim` removes them.
    records: BTreeMap<u64, SlotRecord>,
    /// Slot ids currently handed out as claimed but whose handoff has not
    /// completed yet. Kept in memory only; crash recovery treats every
    /// retained record as an orphan to reap and clean.
    claimed: BTreeSet<u64>,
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
                claimed: BTreeSet::new(),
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
            warming: inner
                .records
                .len()
                .saturating_sub(inner.slots.len())
                .saturating_sub(inner.claimed.len()),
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
            let live_total = inner.records.len().saturating_sub(inner.claimed.len());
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
            total_live: inner.records.len().saturating_sub(inner.claimed.len()),
            capacity: self.config.capacity,
        })
    }

    /// One-shot claim of a live warm slot whose shape exactly matches
    /// `shape`. On success ownership of its [`ProcessSupervisor`] and
    /// [`ProcessHandle`] moves into a [`ClaimedFcSlot`], while its persisted
    /// pool record is retained until the caller completes the explicit
    /// ownership handoff (`complete_claim` / [`ClaimedFcSlot::complete_handoff`])
    /// after its active sandbox record is durable. A crash before completion
    /// leaves the retained record for pool-open recovery to reap and clean.
    /// Dead slots are cleaned first and their records are removed only after
    /// their process is confirmed dead and files cleaned; they are never
    /// handed out.
    pub fn claim(&self, shape: &WarmPoolShape) -> Result<ClaimedFcSlot, WarmPoolError> {
        shape.validate()?;
        let mut had_matching_dead = false;
        loop {
            let dead_slots = {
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
                let mut dead = Vec::new();
                for id in dead_ids {
                    if let Some(slot) = inner.slots.remove(&id) {
                        dead.push(slot);
                    }
                }
                dead
            };
            if !dead_slots.is_empty() {
                let mut cleaned_ids = Vec::new();
                let mut cleanup_error = None;
                for slot in dead_slots {
                    let slot_id = slot.slot_id;
                    if slot.shape == *shape {
                        had_matching_dead = true;
                    }
                    match cleanup_pool_slot(slot, &self.config) {
                        Ok(_) => cleaned_ids.push(slot_id),
                        Err(error) => {
                            cleanup_error.get_or_insert(error);
                        }
                    }
                }
                if !cleaned_ids.is_empty() {
                    let mut inner = lock_unpoisoned(&self.inner);
                    for slot_id in &cleaned_ids {
                        inner.records.remove(slot_id);
                    }
                    if let Err(error) = self.persist_inner(&inner) {
                        cleanup_error.get_or_insert(error);
                    }
                }
                if let Some(error) = cleanup_error {
                    return Err(error);
                }
            }
            let mut candidate: Option<PoolSlot> = None;
            let mut exhaustion: Option<WarmPoolError> = None;
            {
                let mut inner = lock_unpoisoned(&self.inner);
                if inner.closed {
                    return Err(WarmPoolError::Closed);
                }
                let matching_id = inner
                    .slots
                    .iter()
                    .find(|(_, slot)| slot.shape == *shape)
                    .map(|(id, _)| *id);
                if let Some(id) = matching_id {
                    if let Some(slot) = inner.slots.remove(&id) {
                        // The persisted slot record is retained until the
                        // caller completes the explicit ownership handoff.
                        // A crash before completion therefore remains
                        // recoverable from the pool state alone.
                        inner.claimed.insert(id);
                        candidate = Some(slot);
                    }
                }
                if candidate.is_none() {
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
            if let Some(slot) = candidate {
                let slot_id = slot.slot_id;
                let claim_deadline =
                    Instant::now() + Duration::from_millis(CLAIM_PROBE_TIMEOUT_MS);
                if warm_api_ready_until(&slot.api_socket, claim_deadline) {
                    return Ok(ClaimedFcSlot::from_pool_slot(slot));
                }
                cleanup_pool_slot(slot, &self.config)?;
                let mut inner = lock_unpoisoned(&self.inner);
                inner.claimed.remove(&slot_id);
                let removed = inner.records.remove(&slot_id);
                if let Err(error) = self.persist_inner(&inner) {
                    if let Some(record) = removed {
                        inner.records.insert(slot_id, record);
                    }
                    inner.claimed.insert(slot_id);
                    return Err(error);
                }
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
    /// warm pool or consuming warm capacity. Its persisted pool record is
    /// retained until the caller completes the explicit ownership handoff
    /// (`complete_claim`), so a crash before completion stays recoverable.
    /// On any failure the slot is killed, reaped and cleaned before
    /// returning.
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
        // The persisted cold-slot record is retained until the caller
        // completes the explicit ownership handoff, so a crash before the
        // active sandbox record is durable stays recoverable.
        lock_unpoisoned(&self.inner).claimed.insert(slot_id);
        Ok(ClaimedFcSlot::from_pool_slot(slot))
    }

    /// Reap and remove dead warm slots. Returns the removed slot identities.
    pub fn prune(&self) -> Result<PruneReport, WarmPoolError> {
        self.prune_internal()
    }

    /// Number of claimed slots whose persisted pool record is still retained
    /// awaiting the caller's explicit handoff completion.
    pub fn pending_claims(&self) -> usize {
        lock_unpoisoned(&self.inner).claimed.len()
    }

    /// Complete the ownership handoff for a claimed slot whose active
    /// sandbox process record is now durable. Removes the retained pool
    /// record only when the recorded identity matches the claimed slot.
    /// Until this succeeds (or a crash leaves the record stale), pool
    /// recovery reaps and cleans the slot from the retained record.
    pub fn complete_claim(
        &self,
        slot_id: u64,
        identity: ProcessIdentity,
    ) -> Result<(), WarmPoolError> {
        let mut inner = lock_unpoisoned(&self.inner);
        if inner.slots.contains_key(&slot_id) || !inner.claimed.contains(&slot_id) {
            return Err(WarmPoolError::ClaimNotHeld { slot_id });
        }
        let Some(record) = inner.records.get(&slot_id) else {
            return Err(WarmPoolError::ClaimNotHeld { slot_id });
        };
        let Some(recorded) = record.identity else {
            return Err(WarmPoolError::ClaimNotHeld { slot_id });
        };
        if recorded != identity {
            return Err(WarmPoolError::Process {
                slot_id: Some(slot_id),
                error: ProcessError::IdentityMismatch {
                    expected: recorded,
                    actual: identity,
                },
            });
        }
        let removed = inner.records.remove(&slot_id).expect("record checked");
        inner.claimed.remove(&slot_id);
        if let Err(error) = self.persist_inner(&inner) {
            inner.records.insert(slot_id, removed);
            inner.claimed.insert(slot_id);
            return Err(error);
        }
        Ok(())
    }

    /// Stop remaining warm slots one at a time, remove their files and
    /// persisted records only after the process is confirmed dead/reaped and
    /// its files are cleaned, keep only the monotonic slot sequence in the
    /// state cache, and release the pool lease last. Idempotent; never touches
    /// a claimed slot. A crash during close leaves every not-yet-cleaned slot
    /// identity persisted for restart recovery.
    pub fn close(&self) -> Result<CloseReport, WarmPoolError> {
        let _replenish_guard = lock_unpoisoned(&self.replenish_lock);
        {
            let mut inner = lock_unpoisoned(&self.inner);
            if inner.closed {
                return Ok(CloseReport {
                    already_closed: true,
                    slots_closed: 0,
                });
            }
            inner.closed = true;
        }
        let mut failures = Vec::new();
        let mut slots_closed = 0usize;
        loop {
            let slot = {
                let mut inner = lock_unpoisoned(&self.inner);
                let Some(slot_id) = inner.slots.keys().next().copied() else {
                    break;
                };
                inner.slots.remove(&slot_id)
            };
            let Some(slot) = slot else {
                break;
            };
            let slot_id = slot.slot_id;
            let identity = slot.handle.identity;
            match stop_pool_slot(slot, &self.config) {
                Ok(_) => {}
                Err(error) => {
                    failures.push(format!("slot {slot_id}: {error}"));
                    continue;
                }
            }
            match observe_process(&identity) {
                Ok(ProcessObservation::Running { .. }) => {
                    failures.push(format!(
                        "slot {slot_id}: identity {} still running after stop/cleanup",
                        identity.pid
                    ));
                    continue;
                }
                Ok(_) => {}
                Err(error) => {
                    failures.push(format!(
                        "slot {slot_id}: observe identity after stop/cleanup failed: {error}"
                    ));
                    continue;
                }
            }
            let mut inner = lock_unpoisoned(&self.inner);
            inner.records.remove(&slot_id);
            if let Err(error) = self.persist_inner(&inner) {
                failures.push(format!(
                    "slot {slot_id}: persist record removal after cleanup: {error}"
                ));
            } else {
                slots_closed += 1;
            }
        }
        {
            let inner = lock_unpoisoned(&self.inner);
            if let Err(error) = self.persist_inner(&inner) {
                failures.push(format!("persist final state: {error}"));
            }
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
        let dead = {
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
            let mut dead = Vec::new();
            for id in dead_ids {
                if let Some(slot) = inner.slots.remove(&id) {
                    dead.push(slot);
                }
            }
            dead
        };
        if dead.is_empty() {
            return Ok(PruneReport {
                removed: Vec::new(),
            });
        }
        let removed: Vec<PrunedWarmSlot> = dead.iter().map(PoolSlot::summary).collect();
        let mut cleaned_ids = Vec::new();
        let mut failures = Vec::new();
        for slot in dead {
            let slot_id = slot.slot_id;
            match cleanup_pool_slot(slot, &self.config) {
                Ok(_) => cleaned_ids.push(slot_id),
                Err(error) => failures.push(format!("slot {slot_id}: {error}")),
            }
        }
        if !cleaned_ids.is_empty() {
            let mut inner = lock_unpoisoned(&self.inner);
            for slot_id in &cleaned_ids {
                inner.records.remove(slot_id);
            }
            if let Err(error) = self.persist_inner(&inner) {
                failures.push(format!("persist pruned record removal: {error}"));
            }
        }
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
        let ready_deadline = Instant::now() + Duration::from_millis(self.config.ready_timeout_ms);
        let ready_result = supervisor.wait_ready_with(handle, &policy, move |_| {
            warm_api_ready_until(&probe_socket, ready_deadline)
        });
        if let Err(error) = ready_result {
            let mapped = map_ready_error(slot_id, error);
            let _ = supervisor.kill(handle, self.config.kill_grace_ms);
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
            files_result?;
            let mut inner = lock_unpoisoned(&self.inner);
            inner.records.remove(&slot_id);
            self.persist_inner(&inner)?;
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
/// together (pidfd, `/proc` identity, process group) while the pool retains
/// the persisted slot record until [`ClaimedFcSlot::complete_handoff`] says
/// the caller's active sandbox record is durable (a crash before completion
/// is recovered from that retained record). There is no recycle path: a
/// claimed slot can never re-enter the pool. Dropping the slot drops the
/// supervisor, whose `Drop` is the safety net that kills/reaps the child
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

    /// Complete the explicit pool ownership handoff after the caller has
    /// durably persisted its active sandbox process record. Until this is
    /// called the pool retains the slot record for crash recovery; a crash
    /// before completion leaves a stale record that pool open recovers.
    pub fn complete_handoff(&self, pool: &FcWarmPool) -> Result<(), WarmPoolError> {
        pool.complete_claim(self.slot_id, self.handle.identity)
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

/// Ready means the API socket answers `GET /version` with a bounded
/// Firecracker-version JSON response before the absolute `deadline`. The
/// connect, request write and every response read (including trickling
/// endpoints) are nonblocking and bounded by the same absolute deadline; the
/// response size is capped. No boot/device config is ever sent.
fn warm_api_ready_until(api_socket: &Path, deadline: Instant) -> bool {
    if Instant::now() >= deadline || !is_socket_file(api_socket) {
        return false;
    }
    probe_unix_get_version(api_socket, deadline).is_ok()
}

fn probe_unix_get_version(api_socket: &Path, deadline: Instant) -> Result<(), ()> {
    let path_bytes = api_socket.as_os_str().as_bytes();
    if path_bytes.is_empty() || path_bytes.contains(&0) || !api_socket.is_absolute() {
        return Err(());
    }
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if path_bytes.len() >= addr.sun_path.len() {
        return Err(());
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (index, byte) in path_bytes.iter().enumerate() {
        addr.sun_path[index] = *byte as libc::c_char;
    }
    let raw_fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if raw_fd < 0 {
        return Err(());
    }
    // SAFETY: raw_fd is a fresh descriptor owned by `fd` until drop.
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let addr_len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + path_bytes.len() + 1)
        as libc::socklen_t;
    loop {
        if Instant::now() >= deadline {
            return Err(());
        }
        let rc = unsafe {
            libc::connect(
                fd.as_raw_fd(),
                &addr as *const libc::sockaddr_un as *const libc::sockaddr,
                addr_len,
            )
        };
        if rc == 0 {
            break;
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EINPROGRESS) | Some(libc::EAGAIN) => {
                if !wait_fd_until(fd.as_raw_fd(), libc::POLLOUT, deadline) {
                    return Err(());
                }
                let mut so_error: libc::c_int = 0;
                let mut len = size_of::<libc::c_int>() as libc::socklen_t;
                let rc = unsafe {
                    libc::getsockopt(
                        fd.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_ERROR,
                        &mut so_error as *mut libc::c_int as *mut libc::c_void,
                        &mut len,
                    )
                };
                if rc != 0 || so_error != 0 {
                    return Err(());
                }
                break;
            }
            _ => return Err(()),
        }
    }
    let request = b"GET /version HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    write_all_until(fd.as_raw_fd(), request, deadline)?;
    let mut raw: Vec<u8> = Vec::new();
    let mut chunk = [0u8; READY_READ_CHUNK_BYTES];
    loop {
        if let Some(verdict) = ready_response_verdict(&raw) {
            return verdict;
        }
        if raw.len() >= MAX_READY_RESPONSE_BYTES || Instant::now() >= deadline {
            return Err(());
        }
        if !wait_fd_until(fd.as_raw_fd(), libc::POLLIN, deadline) {
            return Err(());
        }
        let read = unsafe {
            libc::recv(
                fd.as_raw_fd(),
                chunk.as_mut_ptr() as *mut libc::c_void,
                chunk.len(),
                0,
            )
        };
        if read > 0 {
            let read = read as usize;
            if raw.len() + read > MAX_READY_RESPONSE_BYTES {
                return Err(());
            }
            raw.extend_from_slice(&chunk[..read]);
        } else if read == 0 {
            return match ready_response_verdict(&raw) {
                Some(verdict) => verdict,
                None => Err(()),
            };
        } else {
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EINTR) | Some(libc::EAGAIN) => continue,
                _ => return Err(()),
            }
        }
    }
}

fn write_all_until(fd: RawFd, bytes: &[u8], deadline: Instant) -> Result<(), ()> {
    let mut offset = 0usize;
    while offset < bytes.len() {
        if Instant::now() >= deadline {
            return Err(());
        }
        let sent = unsafe {
            libc::send(
                fd,
                bytes[offset..].as_ptr() as *const libc::c_void,
                bytes.len() - offset,
                libc::MSG_NOSIGNAL,
            )
        };
        if sent > 0 {
            offset += sent as usize;
            continue;
        }
        if sent == 0 {
            return Err(());
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EAGAIN) => {
                if !wait_fd_until(fd, libc::POLLOUT, deadline) {
                    return Err(());
                }
            }
            _ => return Err(()),
        }
    }
    Ok(())
}

fn wait_fd_until(fd: RawFd, events: libc::c_short, deadline: Instant) -> bool {
    loop {
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let remaining = deadline.saturating_duration_since(now);
        let millis = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
        let timeout_ms = i32::try_from(millis.min(i32::MAX as u64))
            .unwrap_or(i32::MAX)
            .max(1);
        let mut pollfd = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pollfd, 1, timeout_ms) };
        if rc > 0 {
            if pollfd.revents & (events | libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                return Instant::now() < deadline;
            }
            continue;
        }
        if rc == 0 {
            if Instant::now() >= deadline {
                return false;
            }
            continue;
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return false;
    }
}

fn ready_response_verdict(raw: &[u8]) -> Option<Result<(), ()>> {
    let header_end = raw.windows(4).position(|window| window == b"\r\n\r\n")? + 4;
    let headers = match std::str::from_utf8(&raw[..header_end]) {
        Ok(headers) => headers,
        Err(_) => return Some(Err(())),
    };
    let mut lines = headers.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let mut status_parts = status_line.split_whitespace();
    let _version = status_parts.next();
    let status = match status_parts.next().and_then(|value| value.parse::<u16>().ok()) {
        Some(status) => status,
        None => return Some(Err(())),
    };
    let mut content_length: Option<usize> = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                let Ok(length) = value.trim().parse::<usize>() else {
                    return Some(Err(()));
                };
                if length > MAX_READY_RESPONSE_BYTES {
                    return Some(Err(()));
                }
                content_length = Some(length);
            }
        }
    }
    let content_length = match content_length {
        Some(length) => length,
        None => return Some(Err(())),
    };
    let body = &raw[header_end..];
    if body.len() < content_length {
        return None;
    }
    if status != 200 {
        return Some(Err(()));
    }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&body[..content_length]) else {
        return Some(Err(()));
    };
    let ok = value
        .get("firecracker_version")
        .and_then(serde_json::Value::as_str)
        .map(|version| !version.is_empty())
        .unwrap_or(false);
    Some(if ok { Ok(()) } else { Err(()) })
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

/// One `/proc/<pid>/stat` snapshot needed for identity-safe group checks:
/// state, process-group id and start-time ticks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProcGroupStat {
    state: char,
    pgrp: u32,
    start_time_ticks: u64,
}

/// Narrow process-observation seam for identity-safe orphan group cleanup.
/// The real implementation reads `/proc` and signals only verified pidfds;
/// unit tests can inject dynamic leader exit/PID-reuse transitions.
trait OrphanGroupOps {
    fn observe(&self, identity: &ProcessIdentity) -> Result<ProcessObservation, ProcessError>;
    fn stat(&self, pid: u32) -> Option<ProcGroupStat>;
    fn live_members(&self, pgid: u32, exclude_pid: u32) -> io::Result<Vec<(u32, u64)>>;
    fn open_verified(&self, identity: &ProcessIdentity) -> Result<OwnedFd, ProcessError>;
    fn send_signal(
        &self,
        slot_id: Option<u64>,
        identity: &ProcessIdentity,
        pidfd: &OwnedFd,
        signal: i32,
    ) -> Result<(), WarmPoolError>;
}

struct RealOrphanGroupOps;

impl OrphanGroupOps for RealOrphanGroupOps {
    fn observe(&self, identity: &ProcessIdentity) -> Result<ProcessObservation, ProcessError> {
        observe_process(identity)
    }

    fn stat(&self, pid: u32) -> Option<ProcGroupStat> {
        read_proc_group_stat(pid)
    }

    fn live_members(&self, pgid: u32, exclude_pid: u32) -> io::Result<Vec<(u32, u64)>> {
        read_group_live_members(pgid, exclude_pid)
    }

    fn open_verified(&self, identity: &ProcessIdentity) -> Result<OwnedFd, ProcessError> {
        open_verified_pidfd(identity)
    }

    fn send_signal(
        &self,
        slot_id: Option<u64>,
        identity: &ProcessIdentity,
        pidfd: &OwnedFd,
        signal: i32,
    ) -> Result<(), WarmPoolError> {
        send_pidfd_signal(slot_id, identity.pid, pidfd, signal)
    }
}

fn read_proc_group_stat(pid: u32) -> Option<ProcGroupStat> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
    // Trailing fields start at field 3 (state); pgrp is field 5 and
    // starttime is field 22.
    if fields.len() < 20 {
        return None;
    }
    let state = fields[0].chars().next()?;
    let pgrp = fields[2].parse::<u32>().ok()?;
    let start_time_ticks = fields[19].parse::<u64>().ok()?;
    Some(ProcGroupStat {
        state,
        pgrp,
        start_time_ticks,
    })
}

fn read_group_live_members(pgid: u32, exclude_pid: u32) -> io::Result<Vec<(u32, u64)>> {
    let mut members = Vec::new();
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
        let Some(stat) = read_proc_group_stat(pid) else {
            continue;
        };
        if stat.pgrp == pgid && !matches!(stat.state, 'Z' | 'X' | 'x') {
            members.push((pid, stat.start_time_ticks));
        }
    }
    Ok(members)
}

/// True only while the recorded leader identity is still observable
/// (Running or Zombie with the exact recorded start time) and its pgrp is
/// still its own pid. A Gone/PID-reused leader never authorizes any group
/// member signal.
fn leader_group_verified<O: OrphanGroupOps>(
    ops: &O,
    slot_id: Option<u64>,
    identity: &ProcessIdentity,
) -> Result<bool, WarmPoolError> {
    let observation = ops
        .observe(identity)
        .map_err(|error| WarmPoolError::OrphanCleanup {
            slot_id,
            pid: Some(identity.pid),
            reason: error.to_string(),
        })?;
    match observation {
        ProcessObservation::Running { .. } | ProcessObservation::Zombie { .. } => {}
        ProcessObservation::Gone | ProcessObservation::PidReused { .. } => return Ok(false),
    }
    let Some(stat) = ops.stat(identity.pid) else {
        return Ok(false);
    };
    Ok(stat.start_time_ticks == identity.start_time_ticks && stat.pgrp == identity.pid)
}

/// Clean live descendants of an orphaned process group without ever issuing
/// a numeric `kill(-pgid)`: each member is enumerated only while the recorded
/// leader identity still verifies its group, its own `(pid, start_time_ticks)`
/// is verified through `open_verified_pidfd`, its pgrp/state/start time are
/// re-checked after the pidfd is open, and the signal goes through that exact
/// pidfd. If the leader becomes Gone or PID-reused at any point, cleanup stops
/// immediately without touching the replacement process or its descendants.
fn cleanup_orphan_group_verified<O: OrphanGroupOps>(
    ops: &O,
    slot_id: Option<u64>,
    identity: &ProcessIdentity,
    deadline: Instant,
) -> Result<(), WarmPoolError> {
    loop {
        if !leader_group_verified(ops, slot_id, identity)? {
            return Ok(());
        }
        let members = ops
            .live_members(identity.pid, identity.pid)
            .map_err(|error| WarmPoolError::OrphanCleanup {
                slot_id,
                pid: Some(identity.pid),
                reason: format!("scan process group {}: {error}", identity.pid),
            })?;
        if members.is_empty() {
            return Ok(());
        }
        for (member_pid, start_time_ticks) in members {
            if !leader_group_verified(ops, slot_id, identity)? {
                return Ok(());
            }
            let member_identity = ProcessIdentity {
                pid: member_pid,
                start_time_ticks,
            };
            let pidfd = match ops.open_verified(&member_identity) {
                Ok(pidfd) => pidfd,
                Err(ProcessError::ProcUnavailable { .. } | ProcessError::PidReused { .. }) => {
                    continue;
                }
                Err(error) => {
                    return Err(WarmPoolError::OrphanCleanup {
                        slot_id,
                        pid: Some(member_pid),
                        reason: format!("open verified member pidfd: {error}"),
                    });
                }
            };
            if !leader_group_verified(ops, slot_id, identity)? {
                return Ok(());
            }
            let Some(stat) = ops.stat(member_pid) else {
                continue;
            };
            if stat.start_time_ticks != start_time_ticks
                || stat.pgrp != identity.pid
                || matches!(stat.state, 'Z' | 'X' | 'x')
            {
                continue;
            }
            ops.send_signal(slot_id, &member_identity, &pidfd, libc::SIGKILL)?;
        }
        if !leader_group_verified(ops, slot_id, identity)? {
            return Ok(());
        }
        let remaining = ops
            .live_members(identity.pid, identity.pid)
            .map_err(|error| WarmPoolError::OrphanCleanup {
                slot_id,
                pid: Some(identity.pid),
                reason: format!("rescan process group {}: {error}", identity.pid),
            })?;
        if remaining.is_empty() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(WarmPoolError::OrphanCleanup {
                slot_id,
                pid: Some(identity.pid),
                reason: format!(
                    "process group {} still has live descendants after identity-verified SIGKILL",
                    identity.pid
                ),
            });
        }
        std::thread::sleep(Duration::from_millis(CLEANUP_POLL_MS));
    }
}

fn kill_orphan_identity(
    slot_id: Option<u64>,
    identity: &ProcessIdentity,
    kill_grace_ms: u64,
) -> Result<OrphanOutcome, WarmPoolError> {
    let ops = RealOrphanGroupOps;
    let deadline = Instant::now() + Duration::from_millis(kill_grace_ms.max(1));
    match observe_process(identity).map_err(|error| WarmPoolError::OrphanCleanup {
        slot_id,
        pid: Some(identity.pid),
        reason: error.to_string(),
    })? {
        ProcessObservation::Gone => Ok(OrphanOutcome::AlreadyGone),
        ProcessObservation::PidReused { .. } => Ok(OrphanOutcome::PidReusedUntouched),
        ProcessObservation::Zombie { .. } => {
            cleanup_orphan_group_verified(&ops, slot_id, identity, deadline)?;
            match observe_process(identity).map_err(|error| WarmPoolError::OrphanCleanup {
                slot_id,
                pid: Some(identity.pid),
                reason: error.to_string(),
            })? {
                ProcessObservation::PidReused { .. } => Ok(OrphanOutcome::PidReusedUntouched),
                _ => Ok(OrphanOutcome::ZombieCleaned),
            }
        }
        ProcessObservation::Running { .. } => {
            let pidfd = match ops.open_verified(identity) {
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
            // Descendants/group members are signalled first through verified
            // pidfds while the leader identity still authorizes the group;
            // never fall back to a numeric group signal.
            cleanup_orphan_group_verified(&ops, slot_id, identity, deadline)?;
            send_pidfd_signal(slot_id, identity.pid, &pidfd, libc::SIGKILL)?;
            let final_observation = loop {
                let observation =
                    observe_process(identity).map_err(|error| WarmPoolError::OrphanCleanup {
                        slot_id,
                        pid: Some(identity.pid),
                        reason: error.to_string(),
                    })?;
                match observation {
                    ProcessObservation::Gone
                    | ProcessObservation::PidReused { .. }
                    | ProcessObservation::Zombie { .. } => break observation,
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
            };
            Ok(match final_observation {
                ProcessObservation::PidReused { .. } => OrphanOutcome::PidReusedUntouched,
                _ => OrphanOutcome::Killed,
            })
        }
    }
}

fn send_pidfd_signal(
    slot_id: Option<u64>,
    pid: u32,
    pidfd: &OwnedFd,
    signal: i32,
) -> Result<(), WarmPoolError> {
    // SAFETY: pidfd is an open pidfd for a verified process identity.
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum FakeLeaderMode {
        Running,
        Gone,
        Reused,
    }

    struct FakeOrphanGroupOps {
        leader: ProcessIdentity,
        mode: Cell<FakeLeaderMode>,
        members: RefCell<Vec<(u32, u64)>>,
        replacement_members: Vec<(u32, u64)>,
        signals: RefCell<Vec<u32>>,
        leader_checks: Cell<usize>,
        transition_after_leader_checks: Option<usize>,
        transition_mode: Cell<FakeLeaderMode>,
        transition_after_signal: bool,
        member_scans: Cell<usize>,
    }

    impl FakeOrphanGroupOps {
        fn new(leader: ProcessIdentity, members: Vec<(u32, u64)>) -> Self {
            Self {
                leader,
                mode: Cell::new(FakeLeaderMode::Running),
                members: RefCell::new(members),
                replacement_members: Vec::new(),
                signals: RefCell::new(Vec::new()),
                leader_checks: Cell::new(0),
                transition_after_leader_checks: None,
                transition_mode: Cell::new(FakeLeaderMode::Reused),
                transition_after_signal: false,
                member_scans: Cell::new(0),
            }
        }
    }

    impl OrphanGroupOps for FakeOrphanGroupOps {
        fn observe(
            &self,
            identity: &ProcessIdentity,
        ) -> Result<ProcessObservation, ProcessError> {
            if identity != &self.leader {
                return Ok(ProcessObservation::Gone);
            }
            let checks = self.leader_checks.get() + 1;
            self.leader_checks.set(checks);
            if self
                .transition_after_leader_checks
                .is_some_and(|after| checks >= after)
            {
                self.mode.set(self.transition_mode.get());
            }
            Ok(match self.mode.get() {
                FakeLeaderMode::Running => ProcessObservation::Running { identity: *identity },
                FakeLeaderMode::Gone => ProcessObservation::Gone,
                FakeLeaderMode::Reused => ProcessObservation::PidReused {
                    recorded: *identity,
                    observed_start_time_ticks: identity.start_time_ticks + 1,
                },
            })
        }

        fn stat(&self, pid: u32) -> Option<ProcGroupStat> {
            if pid == self.leader.pid {
                return match self.mode.get() {
                    FakeLeaderMode::Running => Some(ProcGroupStat {
                        state: 'R',
                        pgrp: self.leader.pid,
                        start_time_ticks: self.leader.start_time_ticks,
                    }),
                    FakeLeaderMode::Gone => None,
                    FakeLeaderMode::Reused => Some(ProcGroupStat {
                        state: 'R',
                        pgrp: self.leader.pid,
                        start_time_ticks: self.leader.start_time_ticks + 1,
                    }),
                };
            }
            self.members
                .borrow()
                .iter()
                .find(|(member_pid, _)| *member_pid == pid)
                .map(|(_, start)| ProcGroupStat {
                    state: 'R',
                    pgrp: self.leader.pid,
                    start_time_ticks: *start,
                })
        }

        fn live_members(&self, pgid: u32, exclude_pid: u32) -> io::Result<Vec<(u32, u64)>> {
            self.member_scans.set(self.member_scans.get() + 1);
            if pgid != self.leader.pid {
                return Ok(Vec::new());
            }
            Ok(self
                .members
                .borrow()
                .iter()
                .copied()
                .filter(|(pid, _)| *pid != exclude_pid)
                .collect())
        }

        fn open_verified(
            &self,
            identity: &ProcessIdentity,
        ) -> Result<OwnedFd, ProcessError> {
            if self
                .members
                .borrow()
                .iter()
                .any(|(pid, start)| *pid == identity.pid && *start == identity.start_time_ticks)
            {
                Ok(File::open("/dev/null")
                    .expect("open /dev/null")
                    .into())
            } else {
                Err(ProcessError::PidReused {
                    recorded: *identity,
                    observed_start_time_ticks: identity.start_time_ticks + 1,
                })
            }
        }

        fn send_signal(
            &self,
            _slot_id: Option<u64>,
            identity: &ProcessIdentity,
            _pidfd: &OwnedFd,
            _signal: i32,
        ) -> Result<(), WarmPoolError> {
            self.signals.borrow_mut().push(identity.pid);
            if self.transition_after_signal {
                self.mode.set(FakeLeaderMode::Reused);
                *self.members.borrow_mut() = self.replacement_members.clone();
            } else {
                self.members
                    .borrow_mut()
                    .retain(|(pid, _)| *pid != identity.pid);
            }
            Ok(())
        }
    }

    #[test]
    fn orphan_group_cleanup_stops_on_dynamic_leader_exit_and_pid_reuse_with_descendants() {
        let leader = ProcessIdentity {
            pid: 4000,
            start_time_ticks: 100,
        };
        let old_descendant = (4100u32, 200u64);
        let reused_descendant = (4200u32, 300u64);
        let mut ops = FakeOrphanGroupOps::new(leader, vec![old_descendant]);
        ops.replacement_members = vec![reused_descendant];
        ops.transition_after_signal = true;
        let deadline = Instant::now() + Duration::from_secs(2);
        cleanup_orphan_group_verified(&ops, Some(1), &leader, deadline)
            .expect("cleanup returns once leader identity changes");
        assert_eq!(*ops.signals.borrow(), vec![old_descendant.0]);
        assert!(
            !ops.signals.borrow().contains(&reused_descendant.0),
            "reused pid's descendant must never be signalled"
        );
        assert!(
            !ops.signals.borrow().contains(&leader.pid),
            "leader is signalled only through its own verified pidfd path"
        );
    }

    #[test]
    fn orphan_group_cleanup_stops_when_leader_goes_gone_before_member_signal() {
        let leader = ProcessIdentity {
            pid: 5000,
            start_time_ticks: 100,
        };
        let descendant = (5100u32, 200u64);
        let mut ops = FakeOrphanGroupOps::new(leader, vec![descendant]);
        // First leader check passes; the member's pre-signal re-check sees Gone.
        ops.transition_after_leader_checks = Some(2);
        ops.transition_mode.set(FakeLeaderMode::Gone);
        let deadline = Instant::now() + Duration::from_secs(2);
        cleanup_orphan_group_verified(&ops, Some(1), &leader, deadline).expect("cleanup stops");
        assert!(ops.signals.borrow().is_empty());
    }

    #[test]
    fn orphan_group_cleanup_never_scans_or_signals_for_reused_leader() {
        let leader = ProcessIdentity {
            pid: 6000,
            start_time_ticks: 100,
        };
        let replacement_descendant = (6200u32, 300u64);
        let ops = FakeOrphanGroupOps::new(leader, vec![replacement_descendant]);
        ops.mode.set(FakeLeaderMode::Reused);
        let deadline = Instant::now() + Duration::from_secs(2);
        cleanup_orphan_group_verified(&ops, Some(1), &leader, deadline).expect("cleanup stops");
        assert_eq!(ops.member_scans.get(), 0);
        assert!(ops.signals.borrow().is_empty());
    }

    #[test]
    fn ready_response_verdict_bounds_size_and_requires_version_json() {
        let version_body = r#"{"firecracker_version":"1.0.0"}"#;
        let ok_response = format!(
            "HTTP/1.1 200 \r\nContent-Length: {}\r\n\r\n{}",
            version_body.len(),
            version_body
        );
        assert_eq!(ready_response_verdict(ok_response.as_bytes()), Some(Ok(())));

        let oversized = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            MAX_READY_RESPONSE_BYTES + 1
        );
        assert_eq!(ready_response_verdict(oversized.as_bytes()), Some(Err(())));

        let incomplete = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{{\"fire",
            version_body.len()
        );
        assert_eq!(ready_response_verdict(incomplete.as_bytes()), None);

        let wrong_status = "HTTP/1.1 500 Err\r\nContent-Length: 0\r\n\r\n";
        assert_eq!(ready_response_verdict(wrong_status.as_bytes()), Some(Err(())));

        let missing_version = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}";
        assert_eq!(ready_response_verdict(missing_version.as_bytes()), Some(Err(())));
    }

    #[test]
    fn orphan_group_cleanup_signals_verified_descendant_then_finishes() {
        let leader = ProcessIdentity {
            pid: 7000,
            start_time_ticks: 100,
        };
        let descendant = (7100u32, 200u64);
        let ops = FakeOrphanGroupOps::new(leader, vec![descendant]);
        let deadline = Instant::now() + Duration::from_secs(2);
        cleanup_orphan_group_verified(&ops, Some(1), &leader, deadline).expect("cleanup");
        assert_eq!(*ops.signals.borrow(), vec![descendant.0]);
    }
}
