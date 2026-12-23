//! Phase 2/3 live-capture boundary for the synchronous Firecracker Runtime.
//! Diff split/prefault/validation carry nearest-first read-only parent memory
//! layers (`--parent-store` chain) so forked children capture layered Diffs.
//!
//! This module owns the process/fd/proof/artifact boundary between the FC
//! backend and the existing `memsnap` CLI without depending on the control
//! service or the FC backend itself:
//!
//! - identity-bound brokering of the paused FC process's `guest_mem` memfd,
//!   `/proc/<pid>/maps`, `pagemap` and `smaps` through `pidfd_open` /
//!   `pidfd_getfd` (the Runtime is FC's ancestor and owns its single reaper);
//! - per-VM `guest_mem` smaps `Swap:` pre/post proofs in one paused
//!   pid/start-time/pause epoch, bracketing the parentless live root capture
//!   (`RootProofTracker` / `observe_guest_smaps_swap_proof`); any missing,
//!   stale, identity-changing or nonzero-swap proof rejects the capture before
//!   land/publish (post-proof rejection discards the deferred child);
//! - the deferred `memsnap split --live --incremental --defer-land` child:
//!   inherited-fd spawn, piped `captured <mhash>` / `landed <mhash>` protocol,
//!   bounded stdout/stderr/log reads, explicit land / force-land / safe
//!   pre-land abort, process-group cleanup and timeouts, and manifest
//!   depth/fs_root/tail/closure validation after land;
//! - the KVM∪`LOG_SHMFD` dirty-union fetch / prefault-plan / pre-fault
//!   invocation helpers used by the FC backend (the root capture itself is
//!   parentless and must never carry a parent or dirty bitmap; absent slots
//!   read as zero only inside the verified pre+post proof interval).
//!
//! The API is synchronous and owns its own [`ProcessSupervisor`] per capture
//! child; callers keep their long-lived nydusd/FC supervisor. No Tokio, no new
//! storage format, no memory algorithm rewrite: the existing `memsnap` live
//! split/land and prefault-plan codecs remain the implementation.
//!
//! # Synchronous FC-backend entry points
//!
//! Fresh root: observe the pause instant with [`monotonic_now_ns`], call
//! [`capture_root_live`] (pre-proof -> parentless deferred capture ->
//! post-proof, same paused pid/start-time/pause-seq), then while still paused
//! [`VerifiedRootCapture::settle_dirty_baseline`] for `dirty=union`, acquire
//! [`VerifiedRootCapture::resume_gate`], resume FC, call
//! [`VerifiedRootCapture::mark_resumed`], then
//! [`VerifiedRootCapture::land`]/[`force_land`](VerifiedRootCapture::force_land)
//! and publish the receipt's manifest (`root_interval` carries the verified
//! pre+post proof). Parented Diff: [`fetch_guest_dirty_log`] ->
//! [`run_prefault_plan`] + [`apply_prefault_outcome`] -> [`capture_diff_live`] ->
//! resume -> `mark_vm_resumed` -> [`DeferredLiveCapture::land`]/
//! [`force_land`](DeferredLiveCapture::force_land). Discard before land with
//! [`DeferredLiveCapture::abort_before_land`] (never auto-lands on drop).
//! [`validate_landed_manifest`] / [`validate_landed_manifest_layered`] are the
//! reusable depth/fs_root/tail/closure checks for same-operation
//! retry/reconciliation across a child store and its parent layers.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{ChildStderr, ChildStdin, ChildStdout};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::dax_dirty::decode_hex_words;
use crate::hash::{hash_to_hex, hex_to_hash_strict, object_hash, Hash};
use crate::memserve;
use crate::memsnap::{
    verify_memory_closure, MANIFEST_MAX_DEPTH, MANIFEST_VERSION_FC, MANIFEST_VERSION_FC_SPARSE,
    MTAIL_TAG, PAGE_SIZE,
};
use crate::memsnap_fc::{dirty_log_present_set, LiveRegion, LiveRegionVa};
use crate::memsnap_prefault::{
    decide_swap_proof, read_guest_smaps_swap, read_swap_evidence, GuestSwapEvidence, SwapEvidence,
    SwapProof, DEFAULT_PREFAULT_MAX_MIB, PREFAULT_MAX_MIB_ENV, PREFAULT_SWAP_FLOOR_MIB_ENV,
};
use crate::pack_store::MemStore;
use crate::sandbox_runtime::{
    evaluate_root_guard, CaptureWindow, CapturedArtifactRef, DirtyMode, FcProcessIdentity,
    OperationId, PauseContext, ResumeFence, RootGuardVerdict, RootProofInterval, RootProofPhase,
    RuntimeConfigV1, RuntimeError, StoreConsistent, SwapCleanProof, SwapProofFailure,
    SwapProofSource,
};
use crate::sandbox_runtime_process::{
    observe_process, open_verified_pidfd, pidfd_getfd, ExitInfo, ProcessError, ProcessHandle,
    ProcessObservation, ProcessSpec, ProcessSupervisor, StdioSpec,
};

/// Child fd numbers used by the inherited-fd capture protocol.
pub const MEMFD_CHILD_FD: RawFd = 10;
/// Brokered `/proc/<fc-pid>/maps` target fd.
pub const MAPS_CHILD_FD: RawFd = 11;
/// Brokered `/proc/<fc-pid>/pagemap` target fd.
pub const PAGEMAP_CHILD_FD: RawFd = 12;
/// Brokered `/proc/<fc-pid>/smaps` target fd.
pub const SMAPS_CHILD_FD: RawFd = 13;

/// Hard cap on a capture child's stdout protocol stream (bytes).
pub const MAX_CAPTURE_STDOUT_BYTES: usize = 64 * 1024;
/// Hard cap on one protocol line (bytes, excluding newline).
pub const MAX_CAPTURE_LINE_BYTES: usize = 4096;
/// Hard cap on the retained stderr tail (bytes).
pub const MAX_CAPTURE_STDERR_BYTES: usize = 64 * 1024;
/// Hard cap on a `GET /vm/guest-dirty-log` response body.
pub const MAX_DIRTY_LOG_BYTES: usize = 8 * 1024 * 1024;
/// Hard cap on a vmstate artifact inspected by the capture boundary.
pub const MAX_VMSTATE_BYTES: u64 = 128 * 1024 * 1024;
/// Hard cap on `/proc/<pid>/maps` or `/proc/<pid>/smaps` text reads.
pub const MAX_PROC_TEXT_BYTES: usize = 64 * 1024 * 1024;
/// Hard cap on an HTTP response read by the bounded client.
pub const MAX_HTTP_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
/// Hard cap on HTTP response headers.
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
/// Hard cap on a bounded log-tail read.
pub const MAX_LOG_TAIL_BYTES: usize = 64 * 1024;
/// Maximum bytes one drain pass reads per stream before returning to the
/// caller's deadline/reap loop (bounds continuous-flood output).
const MAX_DRAIN_BYTES_PER_PASS: usize = 64 * 1024;
/// Bounded grace for draining pipes to EOF after a capture child exits.
const OUTPUT_DRAIN_GRACE_MS: u64 = 1_000;

const ENV_SCRUBBED: &[&str] = &[
    "AGENTVFS_MEM_SPARSE",
    "AGENTVFS_PREFAULT_PROC_ROOT",
    "AGENTVFS_PREFAULT_MAX_MIB",
    "AGENTVFS_PREFAULT_SWAP_FLOOR_MIB",
    "AGENTVFS_MEM_OPEN_TIMING",
    "AGENTVFS_LAND_THREADS",
    "AGENTVFS_STORE_ZSTD",
    "AGENTVFS_STORE_V4",
];
const GUEST_MEM_MAPS_PATH: &str = "/memfd:guest_mem (deleted)";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Identity-binding failure for `/proc/<pid>` or fd brokering.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IdentityBindingError {
    InvalidIdentity,
    NotRunning { state: String },
    PidReused { observed_start_time_ticks: u64 },
    Proc { pid: u32, reason: String },
    Open { path: String, reason: String },
}

impl std::fmt::Display for IdentityBindingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IdentityBindingError::InvalidIdentity => {
                write!(
                    f,
                    "invalid FC process identity (pid/start_time_ticks must be non-zero)"
                )
            }
            IdentityBindingError::NotRunning { state } => {
                write!(f, "FC process is not running ({state})")
            }
            IdentityBindingError::PidReused {
                observed_start_time_ticks,
            } => write!(
                f,
                "FC pid was reused (observed start_time_ticks {observed_start_time_ticks})"
            ),
            IdentityBindingError::Proc { pid, reason } => {
                write!(f, "cannot observe FC process {pid}: {reason}")
            }
            IdentityBindingError::Open { path, reason } => {
                write!(f, "cannot open identity-bound {path}: {reason}")
            }
        }
    }
}

impl std::error::Error for IdentityBindingError {}

/// Structured error for the capture boundary. Every error is fail-closed:
/// `committed()` and `lineage_advanced()` are always false.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureError {
    InvalidRequest {
        reason: String,
    },
    Process {
        error: ProcessError,
    },
    Identity {
        error: IdentityBindingError,
    },
    Broker {
        detail: String,
    },
    SwapProofUnavailable {
        phase: RootProofPhase,
        failure: SwapProofFailure,
    },
    AbsentZeroingUnsafe {
        reason: String,
    },
    Timeout {
        phase: String,
        timeout_ms: u64,
        detail: String,
    },
    ChildExited {
        phase: String,
        child: u32,
        status: i32,
        stderr_tail: String,
    },
    ChildLost {
        phase: String,
        detail: String,
        stderr_tail: String,
    },
    Protocol {
        phase: String,
        detail: String,
        stderr_tail: String,
    },
    OutputOverflow {
        stream: String,
        limit: usize,
        detail: String,
    },
    Manifest {
        manifest: Hash,
        reason: String,
    },
    LandFailed {
        manifest: Hash,
        detail: String,
        store_consistent: bool,
    },
    PostFetchUncertain {
        phase: String,
        detail: String,
    },
    DirtyFetch {
        detail: String,
        uncertain: bool,
    },
    PrefaultUnsafe {
        detail: String,
    },
    Http {
        phase: String,
        stage: String,
        detail: String,
    },
    OperationIdMismatch {
        expected: OperationId,
        actual: OperationId,
    },
    ManifestMismatch {
        expected: Hash,
        actual: Hash,
    },
    DepthMismatch {
        expected: u32,
        actual: u32,
    },
    State {
        detail: String,
    },
    Io {
        path: String,
        action: String,
        reason: String,
    },
}

impl CaptureError {
    /// Capture errors never report partial publication as committed.
    pub fn committed(&self) -> bool {
        false
    }

    /// Capture errors never advance lineage.
    pub fn lineage_advanced(&self) -> bool {
        false
    }

    /// Whether the store is left in a consistent (torn-tail-safe) state.
    /// The deferred capture mutates the store only inside `land`, whose
    /// failure paths are torn-tail-safe by the store's own rules.
    pub fn store_consistent(&self) -> bool {
        !matches!(self, CaptureError::InvalidRequest { .. })
    }

    /// Fail-closed classification when the caller knows the dirty fetch was
    /// already issued: lost/uncertain children and post-fetch failures must
    /// not be treated as retryable pre-fetch failures.
    pub fn is_post_fetch_uncertain(&self) -> bool {
        matches!(
            self,
            CaptureError::ChildLost { .. }
                | CaptureError::PostFetchUncertain { .. }
                | CaptureError::LandFailed { .. }
        )
    }

    pub fn to_runtime_error(&self) -> RuntimeError {
        match self {
            CaptureError::InvalidRequest { reason } => RuntimeError::InvalidRequest {
                reason: reason.clone(),
            },
            CaptureError::Process { error } => error.to_runtime_error(),
            CaptureError::Identity { error } => RuntimeError::InvalidRequest {
                reason: error.to_string(),
            },
            CaptureError::Broker { detail } => RuntimeError::InvalidRequest {
                reason: format!("capture broker: {detail}"),
            },
            CaptureError::SwapProofUnavailable { phase, failure } => {
                RuntimeError::SwapProofUnavailable {
                    phase: *phase,
                    failure: failure.clone(),
                }
            }
            CaptureError::AbsentZeroingUnsafe { reason } => RuntimeError::PrefaultUnsafe {
                detail: format!(
                    "root absent-slot zeroing outside verified proof interval: {reason}"
                ),
            },
            CaptureError::Timeout {
                phase, timeout_ms, ..
            } => RuntimeError::Timeout {
                phase: phase.clone(),
                timeout_ms: *timeout_ms,
            },
            CaptureError::ChildExited { child, status, .. } => RuntimeError::ChildExited {
                child: u64::from(*child),
                status: *status,
            },
            CaptureError::ChildLost { detail, .. } => RuntimeError::PostFetchUncertain {
                detail: format!("capture child lost: {detail}"),
            },
            CaptureError::Protocol { phase, detail, .. } => RuntimeError::InvalidRequest {
                reason: format!("capture protocol ({phase}): {detail}"),
            },
            CaptureError::OutputOverflow { stream, limit, .. } => RuntimeError::InvalidRequest {
                reason: format!("capture {stream} exceeded {limit} bytes"),
            },
            CaptureError::Manifest { .. } => RuntimeError::LandFailed {
                store_consistent: StoreConsistent,
            },
            CaptureError::LandFailed { .. } => RuntimeError::LandFailed {
                store_consistent: StoreConsistent,
            },
            CaptureError::PostFetchUncertain { detail, .. } => RuntimeError::PostFetchUncertain {
                detail: detail.clone(),
            },
            CaptureError::DirtyFetch { detail, uncertain } => {
                if *uncertain {
                    RuntimeError::PostFetchUncertain {
                        detail: format!("dirty fetch-and-clear uncertain: {detail}"),
                    }
                } else {
                    RuntimeError::DirtyTrackingUnavailable {
                        detail: detail.clone(),
                    }
                }
            }
            CaptureError::PrefaultUnsafe { detail } => RuntimeError::PrefaultUnsafe {
                detail: detail.clone(),
            },
            CaptureError::Http {
                phase,
                stage,
                detail,
            } => RuntimeError::InvalidRequest {
                reason: format!("capture HTTP {phase} ({stage}): {detail}"),
            },
            CaptureError::OperationIdMismatch { expected, actual } => {
                RuntimeError::OperationIdMismatch {
                    expected: expected.clone(),
                    actual: actual.clone(),
                }
            }
            CaptureError::ManifestMismatch { expected, actual } => RuntimeError::InvalidRequest {
                reason: format!(
                    "captured manifest mismatch: expected {}, got {}",
                    hash_to_hex(expected),
                    hash_to_hex(actual)
                ),
            },
            CaptureError::DepthMismatch { expected, actual } => RuntimeError::InvalidRequest {
                reason: format!(
                    "captured manifest depth mismatch: expected {expected}, got {actual}"
                ),
            },
            CaptureError::State { detail } => RuntimeError::InvalidRequest {
                reason: format!("capture state: {detail}"),
            },
            CaptureError::Io {
                path,
                action,
                reason,
            } => RuntimeError::InvalidRequest {
                reason: format!("capture I/O {action} {path}: {reason}"),
            },
        }
    }
}

impl From<ProcessError> for CaptureError {
    fn from(error: ProcessError) -> Self {
        CaptureError::Process { error }
    }
}

impl From<IdentityBindingError> for CaptureError {
    fn from(error: IdentityBindingError) -> Self {
        CaptureError::Identity { error }
    }
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CaptureError::InvalidRequest { reason } => {
                write!(f, "invalid capture request: {reason}")
            }
            CaptureError::Process { error } => write!(f, "capture process: {error}"),
            CaptureError::Identity { error } => write!(f, "capture identity: {error}"),
            CaptureError::Broker { detail } => write!(f, "capture broker: {detail}"),
            CaptureError::SwapProofUnavailable { phase, failure } => {
                write!(f, "swap proof unavailable ({phase:?}): {failure}")
            }
            CaptureError::AbsentZeroingUnsafe { reason } => {
                write!(f, "absent-zeroing unsafe: {reason}")
            }
            CaptureError::Timeout {
                phase,
                timeout_ms,
                detail,
            } => write!(
                f,
                "capture timeout in {phase} after {timeout_ms}ms: {detail}"
            ),
            CaptureError::ChildExited {
                phase,
                child,
                status,
                stderr_tail,
            } => write!(
                f,
                "capture child {child} exited in {phase} with status {status}: {stderr_tail}"
            ),
            CaptureError::ChildLost {
                phase,
                detail,
                stderr_tail,
            } => write!(
                f,
                "capture child lost in {phase}: {detail}; stderr: {stderr_tail}"
            ),
            CaptureError::Protocol {
                phase,
                detail,
                stderr_tail,
            } => write!(
                f,
                "capture protocol error in {phase}: {detail}; stderr: {stderr_tail}"
            ),
            CaptureError::OutputOverflow {
                stream,
                limit,
                detail,
            } => write!(f, "capture {stream} overflow over {limit} bytes: {detail}"),
            CaptureError::Manifest { manifest, reason } => write!(
                f,
                "captured manifest {} invalid: {reason}",
                hash_to_hex(manifest)
            ),
            CaptureError::LandFailed {
                manifest,
                detail,
                store_consistent,
            } => write!(
                f,
                "land failed for {} (store_consistent={store_consistent}): {detail}",
                hash_to_hex(manifest)
            ),
            CaptureError::PostFetchUncertain { phase, detail } => {
                write!(f, "post-fetch uncertainty in {phase}: {detail}")
            }
            CaptureError::DirtyFetch { detail, uncertain } => {
                write!(f, "dirty fetch failed (uncertain={uncertain}): {detail}")
            }
            CaptureError::PrefaultUnsafe { detail } => write!(f, "prefault unsafe: {detail}"),
            CaptureError::Http {
                phase,
                stage,
                detail,
            } => write!(f, "capture HTTP {phase} failed at {stage}: {detail}"),
            CaptureError::OperationIdMismatch { expected, actual } => write!(
                f,
                "operation id mismatch: expected {expected:?}, got {actual:?}"
            ),
            CaptureError::ManifestMismatch { expected, actual } => write!(
                f,
                "manifest mismatch: expected {}, got {}",
                hash_to_hex(expected),
                hash_to_hex(actual)
            ),
            CaptureError::DepthMismatch { expected, actual } => {
                write!(
                    f,
                    "manifest depth mismatch: expected {expected}, got {actual}"
                )
            }
            CaptureError::State { detail } => write!(f, "capture state: {detail}"),
            CaptureError::Io {
                path,
                action,
                reason,
            } => write!(f, "capture I/O {action} {path}: {reason}"),
        }
    }
}

impl std::error::Error for CaptureError {}

fn invalid(reason: impl Into<String>) -> CaptureError {
    CaptureError::InvalidRequest {
        reason: reason.into(),
    }
}

fn state_error(detail: impl Into<String>) -> CaptureError {
    CaptureError::State {
        detail: detail.into(),
    }
}

// ---------------------------------------------------------------------------
// Time and capture timeouts
// ---------------------------------------------------------------------------

/// Monotonic nanoseconds shared by proof observations and capture windows.
pub fn monotonic_now_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    if rc != 0 {
        return 0;
    }
    let secs = if ts.tv_sec < 0 { 0 } else { ts.tv_sec as u64 };
    let nanos = if ts.tv_nsec < 0 { 0 } else { ts.tv_nsec as u64 };
    secs.saturating_mul(1_000_000_000).saturating_add(nanos)
}

/// Synchronous timeouts for every capture-boundary wait. All waits are
/// bounded and kill/reap their process group before returning on timeout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct CaptureTimeouts {
    pub capture_ms: u64,
    pub land_ms: u64,
    pub abort_ms: u64,
    pub prefault_ms: u64,
    pub dirty_fetch_ms: u64,
    pub kill_grace_ms: u64,
    pub poll_interval_ms: u64,
}

impl Default for CaptureTimeouts {
    fn default() -> Self {
        Self {
            capture_ms: 120_000,
            land_ms: 120_000,
            abort_ms: 5_000,
            prefault_ms: 120_000,
            dirty_fetch_ms: 30_000,
            kill_grace_ms: 5_000,
            poll_interval_ms: 10,
        }
    }
}

impl CaptureTimeouts {
    /// Derive capture timeouts from the Runtime v1 typed timeouts and kill
    /// escalation: capture/prefault/dirty waits use `operation_ms`, land uses
    /// `land_ms`, abort is bounded at 5s, and kill escalation comes from the
    /// config.
    pub fn from_runtime_config(config: &RuntimeConfigV1) -> Self {
        Self {
            capture_ms: config.timeouts.operation_ms.max(1),
            land_ms: config.timeouts.land_ms.max(1),
            abort_ms: 5_000,
            prefault_ms: config.timeouts.operation_ms.max(1),
            dirty_fetch_ms: config.timeouts.operation_ms.max(1),
            kill_grace_ms: config.kill_escalation.kill_grace_ms.max(1),
            poll_interval_ms: 10,
        }
    }
}

// ---------------------------------------------------------------------------
// Bounded reads / logs
// ---------------------------------------------------------------------------

/// Fixed-capacity tail of a stream; counts total bytes seen and whether any
/// prefix was dropped.
#[derive(Clone, Debug)]
pub struct BoundedTail {
    max_bytes: usize,
    buf: VecDeque<u8>,
    total_bytes: u64,
    truncated: bool,
}

impl BoundedTail {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            buf: VecDeque::new(),
            total_bytes: 0,
            truncated: false,
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(bytes.len() as u64);
        if self.max_bytes == 0 {
            if !bytes.is_empty() {
                self.truncated = true;
            }
            return;
        }
        if bytes.len() >= self.max_bytes {
            self.buf.clear();
            self.buf.extend(&bytes[bytes.len() - self.max_bytes..]);
            self.truncated = true;
            return;
        }
        let overflow = (self.buf.len() + bytes.len()).saturating_sub(self.max_bytes);
        if overflow > 0 {
            for _ in 0..overflow.min(self.buf.len()) {
                self.buf.pop_front();
            }
            self.truncated = true;
        }
        self.buf.extend(bytes);
    }

    pub fn bytes(&self) -> Vec<u8> {
        self.buf.iter().copied().collect()
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }

    pub fn lossy_string(&self) -> String {
        String::from_utf8_lossy(&self.bytes()).into_owned()
    }
}

/// Read only the last `max_bytes` of a log file using metadata + seek; never
/// loads the whole file into memory.
pub fn read_log_tail_bounded(path: &Path, max_bytes: usize) -> Result<Vec<u8>, CaptureError> {
    let metadata = fs::metadata(path).map_err(|error| CaptureError::Io {
        path: path.display().to_string(),
        action: "stat".into(),
        reason: error.to_string(),
    })?;
    if !metadata.is_file() {
        return Err(invalid(format!(
            "log path {} is not a regular file",
            path.display()
        )));
    }
    if max_bytes == 0 || metadata.len() == 0 {
        return Ok(Vec::new());
    }
    let start = metadata.len().saturating_sub(max_bytes as u64);
    let mut file = File::open(path).map_err(|error| CaptureError::Io {
        path: path.display().to_string(),
        action: "open".into(),
        reason: error.to_string(),
    })?;
    file.seek(SeekFrom::Start(start))
        .map_err(|error| CaptureError::Io {
            path: path.display().to_string(),
            action: "seek".into(),
            reason: error.to_string(),
        })?;
    let mut out = Vec::with_capacity((metadata.len() - start) as usize);
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|error| CaptureError::Io {
            path: path.display().to_string(),
            action: "read".into(),
            reason: error.to_string(),
        })?;
    if out.len() > max_bytes {
        out.truncate(max_bytes);
    }
    Ok(out)
}

fn read_bounded_string_from_file(
    file: &mut File,
    max_bytes: usize,
    label: &str,
) -> Result<String, CaptureError> {
    file.seek(SeekFrom::Start(0))
        .map_err(|error| CaptureError::Io {
            path: label.to_string(),
            action: "seek".into(),
            reason: error.to_string(),
        })?;
    let mut bytes = Vec::new();
    (&mut *file)
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| CaptureError::Io {
            path: label.to_string(),
            action: "read".into(),
            reason: error.to_string(),
        })?;
    if bytes.len() > max_bytes {
        return Err(CaptureError::OutputOverflow {
            stream: label.to_string(),
            limit: max_bytes,
            detail: "proc/log text exceeds the bounded read ceiling".into(),
        });
    }
    String::from_utf8(bytes).map_err(|error| CaptureError::Io {
        path: label.to_string(),
        action: "decode".into(),
        reason: format!("non-UTF-8 text: {error}"),
    })
}

fn write_bounded_log(path: &Path, tail: &BoundedTail) {
    if let Ok(mut file) = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
    {
        let bytes = tail.bytes();
        let start = bytes.len().saturating_sub(MAX_CAPTURE_STDERR_BYTES);
        let _ = file.write_all(&bytes[start..]);
        let _ = file.flush();
    }
}

fn set_nonblocking_fd(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn ensure_cloexec(file: &File) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn poll_fds(fds: &mut [libc::pollfd], timeout_ms: i32) -> io::Result<i32> {
    loop {
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
        if rc >= 0 {
            return Ok(rc);
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(error);
    }
}

fn poll_timeout_ms(remaining: Duration, slice: Duration) -> i32 {
    let wait = remaining.min(slice).max(Duration::from_millis(1));
    wait.as_millis().min(i32::MAX as u128) as i32
}

fn remaining_until(deadline: Instant) -> Option<Duration> {
    let now = Instant::now();
    if now >= deadline {
        None
    } else {
        Some(deadline.saturating_duration_since(now))
    }
}

// ---------------------------------------------------------------------------
// Bounded Unix HTTP client (Firecracker API only; no service dependency)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct BoundedHttpReply {
    status: u16,
    body: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HttpStage {
    Connect,
    Send,
    Receive,
    Protocol,
}

impl HttpStage {
    fn label(self) -> &'static str {
        match self {
            HttpStage::Connect => "connect",
            HttpStage::Send => "send",
            HttpStage::Receive => "receive",
            HttpStage::Protocol => "protocol",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HttpFailure {
    stage: HttpStage,
    detail: String,
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

fn parse_content_length(header_text: &str) -> Result<Option<usize>, String> {
    let mut length = None;
    for line in header_text.lines().skip(1) {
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

fn http_response_status(raw: &[u8]) -> Result<Option<(u16, Option<usize>, usize)>, String> {
    let Some(header_end) = find_header_end(raw) else {
        if raw.len() > MAX_HTTP_HEADER_BYTES {
            return Err("HTTP headers exceed the bounded limit".into());
        }
        return Ok(None);
    };
    if header_end > MAX_HTTP_HEADER_BYTES {
        return Err("HTTP headers exceed the bounded limit".into());
    }
    let header_text =
        std::str::from_utf8(&raw[..header_end]).map_err(|e| format!("non-UTF-8 headers: {e}"))?;
    let status_line = header_text
        .split("\r\n")
        .next()
        .ok_or_else(|| "empty HTTP status line".to_string())?;
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/") {
        return Err(format!("invalid HTTP status line {status_line:?}"));
    }
    let status = parts
        .next()
        .and_then(|token| token.parse::<u16>().ok())
        .ok_or_else(|| format!("invalid HTTP status code in {status_line:?}"))?;
    let length = parse_content_length(header_text)?;
    Ok(Some((status, length, header_end)))
}

fn http_complete(raw: &[u8], max_body: usize) -> Result<bool, String> {
    let Some((status, length, header_end)) = http_response_status(raw)? else {
        return Ok(false);
    };
    if status == 204 || status == 304 || (100..200).contains(&status) {
        return match length {
            Some(0) => Ok(true),
            Some(length) => {
                if length > max_body {
                    return Err(format!(
                        "HTTP body {length} bytes exceeds bounded limit {max_body}"
                    ));
                }
                Ok(raw.len() >= header_end + 4 + length)
            }
            None => Ok(true),
        };
    }
    match length {
        Some(length) => {
            if length > max_body {
                return Err(format!(
                    "HTTP body {length} bytes exceeds bounded limit {max_body}"
                ));
            }
            Ok(raw.len() >= header_end + 4 + length)
        }
        None => Ok(false),
    }
}

fn connect_unix_nonblocking(
    socket: &Path,
    deadline: Instant,
    socket_string: &str,
) -> Result<UnixStream, HttpFailure> {
    let connect_error = |detail: String| HttpFailure {
        stage: HttpStage::Connect,
        detail,
    };
    let path_bytes = socket.as_os_str().as_bytes();
    if path_bytes.is_empty() || path_bytes.contains(&0) {
        return Err(connect_error(format!(
            "{socket_string}: invalid Unix socket path"
        )));
    }
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if path_bytes.len() >= addr.sun_path.len() {
        return Err(connect_error(format!(
            "{socket_string}: path exceeds sockaddr_un.sun_path"
        )));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (dst, src) in addr.sun_path.iter_mut().zip(path_bytes.iter()) {
        *dst = *src as libc::c_char;
    }
    let addr_len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + path_bytes.len() + 1)
        as libc::socklen_t;
    let raw = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if raw < 0 {
        return Err(connect_error(format!(
            "{socket_string}: socket: {}",
            io::Error::last_os_error()
        )));
    }
    let owned = unsafe { OwnedFd::from_raw_fd(raw) };
    loop {
        let Some(remaining) = remaining_until(deadline) else {
            return Err(connect_error(format!(
                "{socket_string}: timed out connecting before deadline"
            )));
        };
        let rc = unsafe {
            libc::connect(
                owned.as_raw_fd(),
                &addr as *const libc::sockaddr_un as *const libc::sockaddr,
                addr_len,
            )
        };
        if rc == 0 {
            return Ok(UnixStream::from(owned));
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EISCONN) => return Ok(UnixStream::from(owned)),
            Some(libc::EINPROGRESS) => loop {
                let Some(remaining) = remaining_until(deadline) else {
                    return Err(connect_error(format!(
                        "{socket_string}: timed out connecting before deadline"
                    )));
                };
                let mut pfd = libc::pollfd {
                    fd: owned.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                let polled = poll_fds(
                    std::slice::from_mut(&mut pfd),
                    poll_timeout_ms(remaining, remaining),
                )
                .map_err(|error| {
                    connect_error(format!("{socket_string}: poll connect: {error}"))
                })?;
                if polled == 0 {
                    continue;
                }
                let mut so_error: libc::c_int = 0;
                let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                let rc = unsafe {
                    libc::getsockopt(
                        owned.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_ERROR,
                        &mut so_error as *mut libc::c_int as *mut libc::c_void,
                        &mut len,
                    )
                };
                if rc != 0 {
                    return Err(connect_error(format!(
                        "{socket_string}: getsockopt SO_ERROR: {}",
                        io::Error::last_os_error()
                    )));
                }
                if so_error == 0 {
                    return Ok(UnixStream::from(owned));
                }
                if so_error == libc::EINPROGRESS || so_error == libc::EAGAIN {
                    continue;
                }
                return Err(connect_error(format!(
                    "{socket_string}: connect failed: {}",
                    io::Error::from_raw_os_error(so_error)
                )));
            },
            Some(libc::EAGAIN) => {
                // AF_UNIX connect queue full: there is no pending connect
                // state, so retry with a bounded sleep until the deadline.
                let sleep = remaining.min(Duration::from_millis(2));
                if sleep.is_zero() {
                    return Err(connect_error(format!(
                        "{socket_string}: timed out connecting before deadline"
                    )));
                }
                std::thread::sleep(sleep);
                continue;
            }
            _ => {
                return Err(connect_error(format!("{socket_string}: {error}")));
            }
        }
    }
}

fn unix_http_bounded(
    socket: &Path,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    timeout: Duration,
    max_response_body: usize,
) -> Result<BoundedHttpReply, HttpFailure> {
    let deadline = Instant::now() + timeout;
    let socket_string = socket.display().to_string();
    let stream = connect_unix_nonblocking(socket, deadline, &socket_string)?;
    let mut stream = stream;
    stream.set_nonblocking(true).map_err(|error| HttpFailure {
        stage: HttpStage::Send,
        detail: format!("{socket_string}: set_nonblocking: {error}"),
    })?;
    let mut request =
        format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    if let Some(payload) = body {
        request.push_str("Content-Type: application/json\r\n");
        request.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    request.push_str("\r\n");
    let mut request_bytes = request.into_bytes();
    if let Some(payload) = body {
        request_bytes.extend_from_slice(payload);
    }
    let mut written = 0usize;
    while written < request_bytes.len() {
        match stream.write(&request_bytes[written..]) {
            Ok(0) => {
                return Err(HttpFailure {
                    stage: HttpStage::Send,
                    detail: format!("{socket_string}: write returned 0"),
                })
            }
            Ok(n) => written += n,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let Some(remaining) = remaining_until(deadline) else {
                    return Err(HttpFailure {
                        stage: HttpStage::Send,
                        detail: format!("{socket_string}: timed out writing request"),
                    });
                };
                let mut pfd = libc::pollfd {
                    fd: stream.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                poll_fds(
                    std::slice::from_mut(&mut pfd),
                    poll_timeout_ms(remaining, remaining),
                )
                .map_err(|error| HttpFailure {
                    stage: HttpStage::Send,
                    detail: format!("{socket_string}: poll write: {error}"),
                })?;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(HttpFailure {
                    stage: HttpStage::Send,
                    detail: format!("{socket_string}: {error}"),
                })
            }
        }
    }
    let mut raw = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                let cap = max_response_body
                    .saturating_add(MAX_HTTP_HEADER_BYTES)
                    .saturating_add(4);
                if raw.len() > cap {
                    return Err(HttpFailure {
                        stage: HttpStage::Protocol,
                        detail: format!("{socket_string}: response exceeds {cap} bytes"),
                    });
                }
                match http_complete(&raw, max_response_body) {
                    Ok(true) => break,
                    Ok(false) => {}
                    Err(detail) => {
                        return Err(HttpFailure {
                            stage: HttpStage::Protocol,
                            detail: format!("{socket_string}: {detail}"),
                        })
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let Some(remaining) = remaining_until(deadline) else {
                    return Err(HttpFailure {
                        stage: HttpStage::Receive,
                        detail: format!("{socket_string}: timed out reading response"),
                    });
                };
                let mut pfd = libc::pollfd {
                    fd: stream.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                poll_fds(
                    std::slice::from_mut(&mut pfd),
                    poll_timeout_ms(remaining, remaining),
                )
                .map_err(|error| HttpFailure {
                    stage: HttpStage::Receive,
                    detail: format!("{socket_string}: poll read: {error}"),
                })?;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(HttpFailure {
                    stage: HttpStage::Receive,
                    detail: format!("{socket_string}: {error}"),
                })
            }
        }
    }
    let Some((status, length, header_end)) =
        http_response_status(&raw).map_err(|detail| HttpFailure {
            stage: HttpStage::Protocol,
            detail: format!("{socket_string}: {detail}"),
        })?
    else {
        return Err(HttpFailure {
            stage: HttpStage::Protocol,
            detail: format!("{socket_string}: connection closed before HTTP headers"),
        });
    };
    let body_bytes = &raw[header_end + 4..];
    let body_len = match length {
        Some(length) => {
            if body_bytes.len() < length {
                return Err(HttpFailure {
                    stage: HttpStage::Protocol,
                    detail: format!(
                        "{socket_string}: truncated HTTP body ({} < Content-Length {length})",
                        body_bytes.len()
                    ),
                });
            }
            length
        }
        None => body_bytes.len(),
    };
    if body_len > max_response_body {
        return Err(HttpFailure {
            stage: HttpStage::Protocol,
            detail: format!(
                "{socket_string}: HTTP body {body_len} exceeds bounded limit {max_response_body}"
            ),
        });
    }
    Ok(BoundedHttpReply {
        status,
        body: body_bytes[..body_len].to_vec(),
    })
}

fn http_detail(reply: &BoundedHttpReply) -> String {
    let body = String::from_utf8_lossy(&reply.body);
    let excerpt: String = body.chars().take(512).collect();
    if excerpt.is_empty() {
        format!("HTTP status {}", reply.status)
    } else {
        format!("HTTP status {}: {excerpt}", reply.status)
    }
}

// ---------------------------------------------------------------------------
// Identity-bound brokering
// ---------------------------------------------------------------------------

fn require_running(identity: &FcProcessIdentity) -> Result<(), IdentityBindingError> {
    if !identity.is_valid() {
        return Err(IdentityBindingError::InvalidIdentity);
    }
    match observe_process(identity) {
        Ok(ProcessObservation::Running { .. }) => Ok(()),
        Ok(ProcessObservation::Zombie { .. }) => Err(IdentityBindingError::NotRunning {
            state: "zombie".into(),
        }),
        Ok(ProcessObservation::Gone) => Err(IdentityBindingError::NotRunning {
            state: "gone".into(),
        }),
        Ok(ProcessObservation::PidReused {
            observed_start_time_ticks,
            ..
        }) => Err(IdentityBindingError::PidReused {
            observed_start_time_ticks,
        }),
        Err(error) => Err(IdentityBindingError::Proc {
            pid: identity.pid,
            reason: error.to_string(),
        }),
    }
}

fn open_identity_pidfd(identity: &FcProcessIdentity) -> Result<OwnedFd, IdentityBindingError> {
    require_running(identity)?;
    let pidfd = open_verified_pidfd(identity).map_err(|error| match error {
        ProcessError::PidReused {
            observed_start_time_ticks,
            ..
        } => IdentityBindingError::PidReused {
            observed_start_time_ticks,
        },
        ProcessError::IdentityMismatch { actual, .. } => IdentityBindingError::PidReused {
            observed_start_time_ticks: actual.start_time_ticks,
        },
        other => IdentityBindingError::Proc {
            pid: identity.pid,
            reason: other.to_string(),
        },
    })?;
    require_running(identity)?;
    Ok(pidfd)
}

fn open_proc_file_identity_bound(
    identity: &FcProcessIdentity,
    pidfd: &OwnedFd,
    leaf: &str,
) -> Result<File, IdentityBindingError> {
    let path = PathBuf::from(format!("/proc/{}/{leaf}", identity.pid));
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) => {
            require_running(identity)?;
            return Err(IdentityBindingError::Open {
                path: path.display().to_string(),
                reason: error.to_string(),
            });
        }
    };
    let _ = pidfd;
    require_running(identity)?;
    ensure_cloexec(&file).map_err(|error| IdentityBindingError::Open {
        path: path.display().to_string(),
        reason: error.to_string(),
    })?;
    Ok(file)
}

/// Identity-bound `/proc/<fc-pid>/pagemap` and `smaps` broker (opened while
/// the recorded identity is verified running with a pidfd held, then
/// re-verified after both opens).
#[derive(Debug)]
pub struct BrokeredProcFds {
    identity: FcProcessIdentity,
    pagemap: File,
    smaps: File,
}

impl BrokeredProcFds {
    pub fn broker(identity: &FcProcessIdentity) -> Result<Self, CaptureError> {
        let pidfd = open_identity_pidfd(identity)?;
        let pagemap = open_proc_file_identity_bound(identity, &pidfd, "pagemap")?;
        let smaps = open_proc_file_identity_bound(identity, &pidfd, "smaps")?;
        require_running(identity)?;
        Ok(Self {
            identity: *identity,
            pagemap,
            smaps,
        })
    }

    pub fn identity(&self) -> FcProcessIdentity {
        self.identity
    }

    pub fn pagemap(&self) -> &File {
        &self.pagemap
    }

    pub fn pagemap_fd(&self) -> RawFd {
        self.pagemap.as_raw_fd()
    }

    pub fn smaps_fd(&self) -> RawFd {
        self.smaps.as_raw_fd()
    }

    pub fn smaps_mut(&mut self) -> &mut File {
        &mut self.smaps
    }

    pub fn rewind_smaps(&mut self) -> Result<(), CaptureError> {
        self.smaps
            .seek(SeekFrom::Start(0))
            .map(|_| ())
            .map_err(|error| CaptureError::Io {
                path: format!("/proc/{}/smaps", self.identity.pid),
                action: "seek".into(),
                reason: error.to_string(),
            })
    }

    pub fn read_smaps_bounded(&mut self, max_bytes: usize) -> Result<String, CaptureError> {
        require_running(&self.identity).map_err(|error| CaptureError::Identity { error })?;
        let text = read_bounded_string_from_file(
            &mut self.smaps,
            max_bytes,
            &format!("/proc/{}/smaps", self.identity.pid),
        )?;
        require_running(&self.identity).map_err(|error| CaptureError::Identity { error })?;
        Ok(text)
    }
}

/// Parse `/proc/<pid>/maps` text into tiled guest-RAM regions using the
/// memsnap_fc tiling rules (single memfd inode, exact `[0, mem_size)` tile).
pub fn parse_guest_mem_maps_text(maps: &str, mem_size: u64) -> crate::Result<Vec<LiveRegion>> {
    Ok(
        crate::memsnap_fc::parse_guest_mem_spans_str(maps, mem_size)?
            .into_iter()
            .map(|(file_off, len, _, _)| LiveRegion { file_off, len })
            .collect(),
    )
}

/// Parse `/proc/<pid>/maps` text into VA-carrying guest-RAM regions.
pub fn parse_guest_mem_maps_va_text(maps: &str, mem_size: u64) -> crate::Result<Vec<LiveRegionVa>> {
    Ok(
        crate::memsnap_fc::parse_guest_mem_spans_str(maps, mem_size)?
            .into_iter()
            .map(|(file_off, len, _, vbase)| LiveRegionVa {
                region: LiveRegion { file_off, len },
                vbase,
            })
            .collect(),
    )
}

/// Identity-bound broker of the paused FC process's `guest_mem` memfd and
/// validated region tiling. The pidfd pins the exact process; the fd scan
/// matches `/memfd:guest_mem (deleted)` and the duplicated fd is verified
/// against the maps inode and declared mem_size.
#[derive(Debug)]
pub struct BrokeredGuestMem {
    identity: FcProcessIdentity,
    mem_size: u64,
    inode: u64,
    memfd: File,
    maps_file: File,
    maps_text: String,
    regions: Vec<LiveRegion>,
    regions_va: Vec<LiveRegionVa>,
}

impl BrokeredGuestMem {
    pub fn broker(identity: &FcProcessIdentity, mem_size: u64) -> Result<Self, CaptureError> {
        if !identity.is_valid() {
            return Err(IdentityBindingError::InvalidIdentity.into());
        }
        if mem_size == 0 || !mem_size.is_multiple_of(PAGE_SIZE) {
            return Err(invalid(format!(
                "guest mem_size {mem_size} is not a non-zero multiple of {PAGE_SIZE}"
            )));
        }
        let pidfd = open_identity_pidfd(identity)?;
        let mut maps_file = open_proc_file_identity_bound(identity, &pidfd, "maps")?;
        let maps_text = read_bounded_string_from_file(
            &mut maps_file,
            MAX_PROC_TEXT_BYTES,
            &format!("/proc/{}/maps", identity.pid),
        )?;
        require_running(identity)?;
        let spans = crate::memsnap_fc::parse_guest_mem_spans_str(&maps_text, mem_size).map_err(
            |error| CaptureError::Broker {
                detail: format!("guest_mem maps parse: {error}"),
            },
        )?;
        let inode = spans[0].2;
        let mut regions = Vec::with_capacity(spans.len());
        let mut regions_va = Vec::with_capacity(spans.len());
        for (file_off, len, _ino, vbase) in &spans {
            regions.push(LiveRegion {
                file_off: *file_off,
                len: *len,
            });
            regions_va.push(LiveRegionVa {
                region: LiveRegion {
                    file_off: *file_off,
                    len: *len,
                },
                vbase: *vbase,
            });
        }
        let fd_dir = PathBuf::from(format!("/proc/{}/fd", identity.pid));
        let entries = fs::read_dir(&fd_dir).map_err(|error| IdentityBindingError::Open {
            path: fd_dir.display().to_string(),
            reason: error.to_string(),
        })?;
        let mut candidates = Vec::new();
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Ok(fdno) = name.parse::<RawFd>() else {
                continue;
            };
            if fdno < 0 {
                continue;
            }
            let link = fs::read_link(entry.path());
            if let Ok(target) = link {
                if target.as_os_str().as_bytes() == GUEST_MEM_MAPS_PATH.as_bytes() {
                    candidates.push(fdno);
                }
            }
        }
        candidates.sort_unstable();
        candidates.dedup();
        if candidates.is_empty() {
            return Err(CaptureError::Broker {
                detail: format!("no {GUEST_MEM_MAPS_PATH} fd in {}/fd", fd_dir.display()),
            });
        }
        let mut mismatch = Vec::new();
        for fdno in candidates {
            let owned = match pidfd_getfd(pidfd.as_raw_fd(), fdno, identity.pid) {
                Ok(owned) => owned,
                Err(error) => {
                    mismatch.push(format!("fd {fdno}: {error}"));
                    continue;
                }
            };
            let file = File::from(owned);
            let metadata = match file.metadata() {
                Ok(metadata) => metadata,
                Err(error) => {
                    mismatch.push(format!("fd {fdno}: fstat: {error}"));
                    continue;
                }
            };
            if metadata.len() != mem_size || metadata.ino() != inode || !metadata.is_file() {
                mismatch.push(format!(
                    "fd {fdno}: size {} ino {} (want size {mem_size} ino {inode})",
                    metadata.len(),
                    metadata.ino()
                ));
                continue;
            }
            require_running(identity)?;
            ensure_cloexec(&file).map_err(|error| CaptureError::Io {
                path: format!("pidfd_getfd(fd {fdno})"),
                action: "set CLOEXEC".into(),
                reason: error.to_string(),
            })?;
            maps_file
                .seek(SeekFrom::Start(0))
                .map_err(|error| CaptureError::Io {
                    path: format!("/proc/{}/maps", identity.pid),
                    action: "rewind".into(),
                    reason: error.to_string(),
                })?;
            return Ok(Self {
                identity: *identity,
                mem_size,
                inode,
                memfd: file,
                maps_file,
                maps_text,
                regions,
                regions_va,
            });
        }
        Err(CaptureError::Broker {
            detail: format!(
                "no brokered guest_mem fd matched size {mem_size} inode {inode}: {}",
                mismatch.join("; ")
            ),
        })
    }

    pub fn from_cow_upper(
        identity: &FcProcessIdentity,
        mem_size: u64,
        memfd: File,
        work_dir: &Path,
    ) -> Result<Self, CaptureError> {
        if !identity.is_valid() {
            return Err(IdentityBindingError::InvalidIdentity.into());
        }
        if mem_size == 0 || !mem_size.is_multiple_of(PAGE_SIZE) {
            return Err(invalid("invalid COW upper size"));
        }
        let metadata = memfd.metadata().map_err(|error| CaptureError::Broker {
            detail: format!("COW upper metadata: {error}"),
        })?;
        if metadata.len() != mem_size {
            return Err(CaptureError::Broker {
                detail: "COW upper size mismatch".into(),
            });
        }
        let vbase = 0x1_0000_0000u64;
        let maps_text = format!(
            "{vbase:016x}-{:016x} rw-s 00000000 00:05 {}        /memfd:guest_mem (deleted)\n",
            vbase + mem_size,
            metadata.ino()
        );
        let path = work_dir.join(format!(
            "cow-upper-maps-{}-{}.txt",
            identity.pid,
            std::process::id()
        ));
        let mut maps_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .map_err(|error| CaptureError::Io {
                path: path.display().to_string(),
                action: "create COW maps".into(),
                reason: error.to_string(),
            })?;
        maps_file
            .write_all(maps_text.as_bytes())
            .map_err(|error| CaptureError::Io {
                path: path.display().to_string(),
                action: "write COW maps".into(),
                reason: error.to_string(),
            })?;
        let _ = fs::remove_file(&path);
        let region = LiveRegion {
            file_off: 0,
            len: mem_size,
        };
        Ok(Self {
            identity: *identity,
            mem_size,
            inode: metadata.ino(),
            memfd,
            maps_file,
            maps_text,
            regions: vec![region],
            regions_va: vec![LiveRegionVa { region, vbase }],
        })
    }

    pub fn identity(&self) -> FcProcessIdentity {
        self.identity
    }

    pub fn mem_size(&self) -> u64 {
        self.mem_size
    }

    pub fn inode(&self) -> u64 {
        self.inode
    }

    pub fn memfd(&self) -> &File {
        &self.memfd
    }

    pub fn memfd_fd(&self) -> RawFd {
        self.memfd.as_raw_fd()
    }

    pub fn maps_fd(&self) -> RawFd {
        self.maps_file.as_raw_fd()
    }

    pub fn maps_text(&self) -> &str {
        &self.maps_text
    }

    pub fn regions(&self) -> &[LiveRegion] {
        &self.regions
    }

    pub fn regions_va(&self) -> &[LiveRegionVa] {
        &self.regions_va
    }

    /// Rewind the brokered maps fd so a freshly spawned child reads from the
    /// start of the text.
    pub fn rewind_maps(&mut self) -> Result<(), CaptureError> {
        self.maps_file
            .seek(SeekFrom::Start(0))
            .map(|_| ())
            .map_err(|error| CaptureError::Io {
                path: format!("/proc/{}/maps", self.identity.pid),
                action: "rewind".into(),
                reason: error.to_string(),
            })
    }
}

fn identity_error_to_proof_failure(
    phase: RootProofPhase,
    identity: &FcProcessIdentity,
    error: IdentityBindingError,
) -> SwapProofFailure {
    match error {
        IdentityBindingError::InvalidIdentity => SwapProofFailure::InvalidIdentity,
        IdentityBindingError::PidReused {
            observed_start_time_ticks,
        } => SwapProofFailure::StartTimeMismatch {
            phase,
            expected: identity.start_time_ticks,
            actual: observed_start_time_ticks,
        },
        IdentityBindingError::NotRunning { state } => SwapProofFailure::InvalidProof {
            reason: format!("FC process {} is not running ({state})", identity.pid),
        },
        IdentityBindingError::Proc { pid, reason } => SwapProofFailure::MalformedEvidence {
            source: SwapProofSource::GuestSmaps,
            reason: format!("cannot observe FC process {pid}: {reason}"),
        },
        IdentityBindingError::Open { path, reason } => SwapProofFailure::MalformedEvidence {
            source: SwapProofSource::GuestSmaps,
            reason: format!("cannot open {path}: {reason}"),
        },
    }
}

fn open_proc_smaps_identity_bound(
    identity: &FcProcessIdentity,
) -> Result<File, IdentityBindingError> {
    let pidfd = open_identity_pidfd(identity)?;
    let smaps = open_proc_file_identity_bound(identity, &pidfd, "smaps")?;
    require_running(identity)?;
    Ok(smaps)
}

/// Observe the per-VM guest_mem smaps `Swap:` proof at one instant for
/// `identity`/`pause_seq`. The smaps read itself is identity-bound to the
/// recorded FC pid/start-time; any missing, malformed, identity-changing or
/// nonzero-swap observation fails closed with `SwapProofUnavailable`.
pub fn observe_guest_smaps_swap_proof(
    phase: RootProofPhase,
    identity: &FcProcessIdentity,
    mem_size: u64,
    pause_seq: u64,
    observed_at_ns: u64,
) -> Result<SwapCleanProof, CaptureError> {
    let map_failure =
        |failure: SwapProofFailure| CaptureError::SwapProofUnavailable { phase, failure };
    if !identity.is_valid() {
        return Err(map_failure(SwapProofFailure::InvalidIdentity));
    }
    if mem_size == 0 || !mem_size.is_multiple_of(PAGE_SIZE) {
        return Err(invalid(format!(
            "guest mem_size {mem_size} is not a non-zero multiple of {PAGE_SIZE}"
        )));
    }
    let mut smaps = match open_proc_smaps_identity_bound(identity) {
        Ok(file) => file,
        Err(error) => {
            return Err(map_failure(identity_error_to_proof_failure(
                phase, identity, error,
            )))
        }
    };
    let smaps_path = format!("/proc/{}/smaps", identity.pid);
    let text = match read_bounded_string_from_file(&mut smaps, MAX_PROC_TEXT_BYTES, &smaps_path) {
        Ok(text) => text,
        Err(CaptureError::Identity { error }) => {
            return Err(map_failure(identity_error_to_proof_failure(
                phase, identity, error,
            )))
        }
        Err(other) => {
            return Err(map_failure(SwapProofFailure::MalformedEvidence {
                source: SwapProofSource::GuestSmaps,
                reason: other.to_string(),
            }))
        }
    };
    if let Err(error) = require_running(identity) {
        return Err(map_failure(identity_error_to_proof_failure(
            phase, identity, error,
        )));
    }
    SwapCleanProof::observe_guest_smaps(
        identity.pid,
        &text,
        mem_size,
        *identity,
        pause_seq,
        observed_at_ns,
    )
    .map_err(map_failure)
}

// ---------------------------------------------------------------------------
// Root swap-clean proof interval guard
// ---------------------------------------------------------------------------

fn failure_phase(failure: &SwapProofFailure) -> RootProofPhase {
    match failure {
        SwapProofFailure::MissingProof { phase }
        | SwapProofFailure::PidMismatch { phase, .. }
        | SwapProofFailure::StartTimeMismatch { phase, .. }
        | SwapProofFailure::PauseSeqMismatch { phase, .. }
        | SwapProofFailure::ProofBeforePause { phase, .. }
        | SwapProofFailure::StaleProof { phase, .. } => *phase,
        SwapProofFailure::ProofNotBeforeCapture { .. } => RootProofPhase::PreCapture,
        SwapProofFailure::SourceMismatch { .. }
        | SwapProofFailure::ProofNotAfterCapture { .. }
        | SwapProofFailure::ResumedBeforeVerification
        | SwapProofFailure::InvalidCaptureWindow { .. } => RootProofPhase::PostCapture,
        _ => RootProofPhase::PostCapture,
    }
}

fn rejected_verdict(failure: SwapProofFailure, dirty_fetch_issued: bool) -> RootGuardVerdict {
    let (resume_fence, resume_allowed) = if dirty_fetch_issued {
        (ResumeFence::StopRestoreRequired, false)
    } else {
        (ResumeFence::BestEffort, true)
    };
    RootGuardVerdict::Rejected {
        failure,
        capture_discarded: true,
        root_manifest_allowed: false,
        land_allowed: false,
        publish_allowed: false,
        resume_fence,
        resume_allowed,
        root_retry_required: true,
    }
}

/// Pure, timestamp-strict root proof tracker: records the per-VM guest_mem
/// smaps pre/post proofs and the capture window, then evaluates the Phase 0
/// root guard (`verify_root_swap_proofs` / `evaluate_root_guard`) with the
/// guest-smaps-only requirement (global swap may be nonzero).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootProofTracker {
    pause: PauseContext,
    pre: Option<SwapCleanProof>,
    capture: Option<CaptureWindow>,
    post: Option<SwapCleanProof>,
    dirty_fetch_issued: bool,
}

impl RootProofTracker {
    pub fn new(pause: PauseContext) -> Result<Self, SwapProofFailure> {
        if !pause.identity.is_valid() {
            return Err(SwapProofFailure::InvalidIdentity);
        }
        if pause.pause_seq == 0 {
            return Err(SwapProofFailure::InvalidProof {
                reason: "pause_seq must be non-zero".into(),
            });
        }
        if let Some(resumed_at_ns) = pause.resumed_at_ns {
            if resumed_at_ns < pause.paused_at_ns {
                return Err(SwapProofFailure::InvalidProof {
                    reason: "resumed_at_ns precedes paused_at_ns".into(),
                });
            }
        }
        Ok(Self {
            pause,
            pre: None,
            capture: None,
            post: None,
            dirty_fetch_issued: false,
        })
    }

    pub fn pause(&self) -> &PauseContext {
        &self.pause
    }

    pub fn set_dirty_fetch_issued(&mut self, issued: bool) {
        self.dirty_fetch_issued = issued;
    }

    pub fn dirty_fetch_issued(&self) -> bool {
        self.dirty_fetch_issued
    }

    fn check_guest_proof(
        &self,
        proof: &SwapCleanProof,
        phase: RootProofPhase,
    ) -> Result<(), SwapProofFailure> {
        proof.validate()?;
        if proof.source != SwapProofSource::GuestSmaps {
            return Err(SwapProofFailure::InvalidProof {
                reason: "root guard requires the per-VM guest_mem smaps Swap: proof (global swap may be nonzero)"
                    .into(),
            });
        }
        if proof.identity.pid != self.pause.identity.pid {
            return Err(SwapProofFailure::PidMismatch {
                phase,
                expected: self.pause.identity.pid,
                actual: proof.identity.pid,
            });
        }
        if proof.identity.start_time_ticks != self.pause.identity.start_time_ticks {
            return Err(SwapProofFailure::StartTimeMismatch {
                phase,
                expected: self.pause.identity.start_time_ticks,
                actual: proof.identity.start_time_ticks,
            });
        }
        if proof.pause_seq != self.pause.pause_seq {
            return Err(SwapProofFailure::PauseSeqMismatch {
                phase,
                expected: self.pause.pause_seq,
                actual: proof.pause_seq,
            });
        }
        if self.pause.resumed_at_ns.is_some() {
            return Err(SwapProofFailure::ResumedBeforeVerification);
        }
        if proof.observed_at_ns < self.pause.paused_at_ns {
            return Err(SwapProofFailure::ProofBeforePause {
                phase,
                observed_at_ns: proof.observed_at_ns,
                paused_at_ns: self.pause.paused_at_ns,
            });
        }
        Ok(())
    }

    pub fn record_pre_proof(&mut self, proof: SwapCleanProof) -> Result<(), SwapProofFailure> {
        if self.pre.is_some() {
            return Err(SwapProofFailure::InvalidProof {
                reason: "pre-capture proof already recorded".into(),
            });
        }
        self.check_guest_proof(&proof, RootProofPhase::PreCapture)?;
        self.pre = Some(proof);
        Ok(())
    }

    pub fn record_post_proof(&mut self, proof: SwapCleanProof) -> Result<(), SwapProofFailure> {
        if self.post.is_some() {
            return Err(SwapProofFailure::InvalidProof {
                reason: "post-capture proof already recorded".into(),
            });
        }
        self.check_guest_proof(&proof, RootProofPhase::PostCapture)?;
        self.post = Some(proof);
        Ok(())
    }

    pub fn record_capture_window(&mut self, window: CaptureWindow) -> Result<(), SwapProofFailure> {
        if window.started_ns > window.finished_ns {
            return Err(SwapProofFailure::InvalidCaptureWindow {
                started_ns: window.started_ns,
                finished_ns: window.finished_ns,
            });
        }
        if self.capture.is_some() {
            return Err(SwapProofFailure::InvalidProof {
                reason: "capture window already recorded".into(),
            });
        }
        self.capture = Some(window);
        Ok(())
    }

    /// Evaluate the strict pre/post interval. Missing proofs/window, stale
    /// observations, identity/pause mismatches, resumed pauses and nonzero
    /// swap all fail closed.
    pub fn evaluate(&self) -> RootGuardVerdict {
        let Some(window) = self.capture else {
            let failure = match (&self.pre, &self.post) {
                (None, _) => SwapProofFailure::MissingProof {
                    phase: RootProofPhase::PreCapture,
                },
                (Some(_), None) => SwapProofFailure::MissingProof {
                    phase: RootProofPhase::PostCapture,
                },
                (Some(_), Some(_)) => SwapProofFailure::InvalidProof {
                    reason: "capture window is missing".into(),
                },
            };
            return rejected_verdict(failure, self.dirty_fetch_issued);
        };
        evaluate_root_guard(
            self.pre.as_ref(),
            self.post.as_ref(),
            window,
            &self.pause,
            self.dirty_fetch_issued,
        )
    }

    pub fn verify(&self) -> Result<RootProofInterval, RootGuardVerdict> {
        match self.evaluate() {
            RootGuardVerdict::Verified { interval, .. } => Ok(interval),
            rejected @ RootGuardVerdict::Rejected { .. } => Err(rejected),
        }
    }

    /// Check that absent-slot zeroing at `at_ns` is inside the verified
    /// pre+post interval.
    pub fn ensure_absent_zero_at(&self, at_ns: u64) -> Result<RootProofInterval, CaptureError> {
        match self.verify() {
            Ok(interval) => {
                if interval.permits_absent_zero_at(at_ns) {
                    Ok(interval)
                } else {
                    Err(CaptureError::AbsentZeroingUnsafe {
                        reason: format!(
                            "capture instant {at_ns}ns is outside the verified root proof interval [{}..={}]",
                            interval.capture_started_ns, interval.capture_finished_ns
                        ),
                    })
                }
            }
            Err(RootGuardVerdict::Rejected { failure, .. }) => {
                Err(CaptureError::SwapProofUnavailable {
                    phase: failure_phase(&failure),
                    failure,
                })
            }
            Err(RootGuardVerdict::Verified { .. }) => unreachable!("verify returned verified"),
        }
    }
}

/// Explicit check that absent slots may be zeroed at `at_ns` for a previously
/// verified interval; false (including any outside-instant timestamp) fails
/// closed.
pub fn ensure_root_absent_zero_allowed(
    interval: &RootProofInterval,
    at_ns: u64,
) -> Result<(), CaptureError> {
    if interval.brackets_capture() && interval.permits_absent_zero_at(at_ns) {
        Ok(())
    } else {
        Err(CaptureError::AbsentZeroingUnsafe {
            reason: format!(
                "instant {at_ns}ns is outside the verified root proof interval [{}..={}] (capture [{}, {}])",
                interval.started_ns,
                interval.finished_ns,
                interval.capture_started_ns,
                interval.capture_finished_ns
            ),
        })
    }
}

// ---------------------------------------------------------------------------
// Dirty union (KVM ∪ LOG_SHMFD) and prefault invocation helpers
// ---------------------------------------------------------------------------

/// One validated slot summary from `GET /vm/guest-dirty-log`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirtySlotSummary {
    pub slot_id: u32,
    pub base_gpa: u64,
    pub size: u64,
    pub bitmap_hex: String,
}

/// Validated `GET /vm/guest-dirty-log` body: the fetch-and-clear union of
/// KVM vCPU dirty bits and vhost-user-fs `LOG_SHMFD` backend dirty bits. The
/// raw body is retained verbatim for `memsnap --dirty-bitmap`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirtyUnionLog {
    pub body: Vec<u8>,
    pub page_size: u64,
    pub slots: Vec<DirtySlotSummary>,
}

impl DirtyUnionLog {
    /// Strictly validate a guest-dirty-log JSON body. Structural mismatches
    /// (unknown fields, wrong page size, slot geometry/bitmap mismatch,
    /// overflow) fail closed; no guessed present set is ever produced.
    pub fn parse(body: &[u8], expected_mem_size: Option<u64>) -> Result<Self, CaptureError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct RawLog {
            slots: Vec<RawSlot>,
            page_size: u64,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct RawSlot {
            slot_id: u32,
            base_gpa: u64,
            size: u64,
            bitmap_hex: String,
        }
        let raw: RawLog =
            serde_json::from_slice(body).map_err(|error| CaptureError::DirtyFetch {
                detail: format!("guest-dirty-log JSON: {error}"),
                uncertain: true,
            })?;
        if raw.page_size != PAGE_SIZE {
            return Err(CaptureError::DirtyFetch {
                detail: format!(
                    "guest-dirty-log page_size {} is not {PAGE_SIZE}",
                    raw.page_size
                ),
                uncertain: true,
            });
        }
        if raw.slots.is_empty() {
            return Err(CaptureError::DirtyFetch {
                detail: "guest-dirty-log has no slots".into(),
                uncertain: true,
            });
        }
        let mut ids = std::collections::BTreeSet::new();
        let mut total_size = 0u64;
        let mut slots = Vec::with_capacity(raw.slots.len());
        for slot in raw.slots {
            if !ids.insert(slot.slot_id) {
                return Err(CaptureError::DirtyFetch {
                    detail: format!("guest-dirty-log duplicate slot_id {}", slot.slot_id),
                    uncertain: true,
                });
            }
            if slot.size == 0
                || !slot.size.is_multiple_of(PAGE_SIZE)
                || !slot.base_gpa.is_multiple_of(PAGE_SIZE)
            {
                return Err(CaptureError::DirtyFetch {
                    detail: format!(
                        "guest-dirty-log slot {} geometry base={:#x} size={:#x} is not page aligned",
                        slot.slot_id, slot.base_gpa, slot.size
                    ),
                    uncertain: true,
                });
            }
            slot.base_gpa
                .checked_add(slot.size)
                .ok_or_else(|| CaptureError::DirtyFetch {
                    detail: format!("guest-dirty-log slot {} GPA range overflows", slot.slot_id),
                    uncertain: true,
                })?;
            let pages = slot.size / PAGE_SIZE;
            let words =
                decode_hex_words(&slot.bitmap_hex).map_err(|error| CaptureError::DirtyFetch {
                    detail: format!("guest-dirty-log slot {}: {error}", slot.slot_id),
                    uncertain: true,
                })?;
            let want_words = pages.div_ceil(64) as usize;
            if words.len() != want_words {
                return Err(CaptureError::DirtyFetch {
                    detail: format!(
                        "guest-dirty-log slot {} bitmap has {} words for {pages} pages (want {want_words})",
                        slot.slot_id,
                        words.len()
                    ),
                    uncertain: true,
                });
            }
            total_size =
                total_size
                    .checked_add(slot.size)
                    .ok_or_else(|| CaptureError::DirtyFetch {
                        detail: "guest-dirty-log total slot size overflows".into(),
                        uncertain: true,
                    })?;
            slots.push(DirtySlotSummary {
                slot_id: slot.slot_id,
                base_gpa: slot.base_gpa,
                size: slot.size,
                bitmap_hex: slot.bitmap_hex,
            });
        }
        if let Some(expected) = expected_mem_size {
            if total_size != expected {
                return Err(CaptureError::DirtyFetch {
                    detail: format!(
                        "guest-dirty-log slots total {total_size} bytes, expected mem_size {expected}"
                    ),
                    uncertain: true,
                });
            }
        }
        Ok(Self {
            body: body.to_vec(),
            page_size: raw.page_size,
            slots,
        })
    }

    /// Decode the dirty present set over the validated guest-RAM regions
    /// through the same `dirty_log_present_set` validator the memsnap split
    /// uses.
    pub fn decode_present(
        &self,
        regions: &[LiveRegion],
        mem_size: u64,
    ) -> Result<Vec<bool>, CaptureError> {
        if mem_size == 0 || !mem_size.is_multiple_of(PAGE_SIZE) {
            return Err(invalid(format!(
                "dirty-log mem_size {mem_size} is not a non-zero multiple of {PAGE_SIZE}"
            )));
        }
        let slot_total = self
            .slots
            .iter()
            .try_fold(0u64, |total, slot| total.checked_add(slot.size))
            .ok_or_else(|| invalid("guest-dirty-log slot size total overflows"))?;
        if slot_total != mem_size {
            return Err(invalid(format!(
                "guest-dirty-log slots total {slot_total} bytes, mem_size {mem_size}"
            )));
        }
        let region_total = regions
            .iter()
            .try_fold(0u64, |total, region| total.checked_add(region.len))
            .ok_or_else(|| invalid("guest region length total overflows"))?;
        if region_total != mem_size {
            return Err(invalid(format!(
                "guest regions tile {region_total} bytes, mem_size {mem_size}"
            )));
        }
        dirty_log_present_set(&self.body, regions, mem_size)
            .map_err(|error| invalid(format!("guest-dirty-log present set: {error}")))
    }
}

fn dirty_fetch_error(stage: HttpStage, detail: String) -> CaptureError {
    let uncertain = !matches!(stage, HttpStage::Connect);
    CaptureError::DirtyFetch { detail, uncertain }
}

/// Fetch-and-clear the paused FC's `GET /vm/guest-dirty-log` union. Must run
/// after backend drain and while paused. Connect failures are reported with
/// `uncertain=false` (request not issued); any failure after connect is
/// conservative (`uncertain=true`) because the fetch-and-clear may have
/// consumed the dirty set.
pub fn fetch_guest_dirty_log(
    fc_api_socket: &Path,
    mem_size: u64,
    timeout_ms: u64,
) -> Result<DirtyUnionLog, CaptureError> {
    if mem_size == 0 || !mem_size.is_multiple_of(PAGE_SIZE) {
        return Err(invalid(format!(
            "guest mem_size {mem_size} is not a non-zero multiple of {PAGE_SIZE}"
        )));
    }
    let timeout = Duration::from_millis(timeout_ms.max(1));
    let reply = unix_http_bounded(
        fc_api_socket,
        "GET",
        "/vm/guest-dirty-log",
        None,
        timeout,
        MAX_DIRTY_LOG_BYTES,
    )
    .map_err(|error| {
        dirty_fetch_error(
            error.stage,
            format!("GET /vm/guest-dirty-log: {}", error.detail),
        )
    })?;
    if reply.status != 200 {
        return Err(CaptureError::DirtyFetch {
            detail: format!("GET /vm/guest-dirty-log: {}", http_detail(&reply)),
            uncertain: true,
        });
    }
    DirtyUnionLog::parse(&reply.body, Some(mem_size))
}

/// Pre-fault census options. The Runtime v1 boundary sets these explicitly
/// on the child environment; ambient legacy knobs are removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PrefaultOptions {
    pub max_mib: u64,
    pub swap_floor_mib: u64,
}

impl Default for PrefaultOptions {
    fn default() -> Self {
        Self {
            max_mib: DEFAULT_PREFAULT_MAX_MIB,
            swap_floor_mib: 0,
        }
    }
}

/// One pre-fault range in guest-physical address space.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrefaultRangeV1 {
    pub gpa: u64,
    pub size: u64,
}

/// The strict pre-fault plan JSON document (exact `{"ranges":[...]}` shape).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrefaultPlanV1 {
    pub ranges: Vec<PrefaultRangeV1>,
}

impl PrefaultPlanV1 {
    pub fn validate(&self) -> Result<(), CaptureError> {
        let mut prev_end = 0u64;
        for (index, range) in self.ranges.iter().enumerate() {
            if range.size == 0 || !range.size.is_multiple_of(PAGE_SIZE) {
                return Err(CaptureError::PrefaultUnsafe {
                    detail: format!(
                        "prefault range {index} size {:#x} is not a positive multiple of {PAGE_SIZE}",
                        range.size
                    ),
                });
            }
            if !range.gpa.is_multiple_of(PAGE_SIZE) {
                return Err(CaptureError::PrefaultUnsafe {
                    detail: format!(
                        "prefault range {index} gpa {:#x} is not page aligned",
                        range.gpa
                    ),
                });
            }
            let end =
                range
                    .gpa
                    .checked_add(range.size)
                    .ok_or_else(|| CaptureError::PrefaultUnsafe {
                        detail: format!("prefault range {index} address overflows"),
                    })?;
            if index > 0 && range.gpa < prev_end {
                return Err(CaptureError::PrefaultUnsafe {
                    detail: format!(
                        "prefault range {index} [{:#x}, {end:#x}) overlaps or precedes its predecessor (end {prev_end:#x})",
                        range.gpa
                    ),
                });
            }
            prev_end = end;
        }
        Ok(())
    }
}

/// Request for the parented-Diff prefault census. A parentless root has no
/// parent inheritance / parent-non-zero union and must not use a prefault
/// plan to justify absent-slot zeroing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrefaultRequest {
    pub operation_id: OperationId,
    pub identity: FcProcessIdentity,
    pub mem_size: u64,
    pub parent_manifest: Hash,
    pub store: PathBuf,
    /// Nearest-first read-only parent memory layers (nested fork chain).
    pub parent_stores: Vec<PathBuf>,
    pub memsnap_binary: PathBuf,
    pub work_dir: PathBuf,
    pub timeouts: CaptureTimeouts,
    pub options: PrefaultOptions,
    pub stderr_log: Option<PathBuf>,
}

/// Outcome of one `memsnap prefault-plan --firecracker` invocation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefaultPlanOutcome {
    pub plan: PrefaultPlanV1,
    pub proof: Option<SwapProofKind>,
    pub stderr_tail: String,
    pub elapsed_ms: u64,
}

/// Serializable mirror of the prefault-plan stderr proof marker.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwapProofKind {
    CleanGlobal,
    CleanGuest,
    InUse,
}

impl From<SwapProof> for SwapProofKind {
    fn from(proof: SwapProof) -> Self {
        match proof {
            SwapProof::CleanGlobal => SwapProofKind::CleanGlobal,
            SwapProof::CleanGuest => SwapProofKind::CleanGuest,
            SwapProof::InUse => SwapProofKind::InUse,
        }
    }
}

impl PrefaultPlanOutcome {
    pub fn is_proven_clean(&self) -> bool {
        matches!(
            self.proof,
            Some(SwapProofKind::CleanGlobal | SwapProofKind::CleanGuest)
        )
    }

    /// Enforce the recognized proof-outcome rules for a prefault-plan
    /// result:
    /// - a missing/malformed proof marker (`proof == None`) is always
    ///   rejected;
    /// - `CleanGlobal`/`CleanGuest` is a proven-safe abstention and must
    ///   yield an empty plan;
    /// - `InUse` requires a non-empty armed-and-faulted plan (an empty plan
    ///   is not a proven abstention).
    pub fn validate_proof_rules(&self) -> Result<(), CaptureError> {
        self.plan.validate()?;
        match (self.proof, self.plan.ranges.is_empty()) {
            (None, _) => Err(CaptureError::PrefaultUnsafe {
                detail: "prefault-plan produced no recognized proof marker (missing or malformed proof channel); refusing an unproven plan"
                    .into(),
            }),
            (
                Some(SwapProofKind::CleanGlobal | SwapProofKind::CleanGuest),
                true,
            ) => Ok(()),
            (
                Some(SwapProofKind::CleanGlobal | SwapProofKind::CleanGuest),
                false,
            ) => Err(CaptureError::PrefaultUnsafe {
                detail: "prefault-plan reported a swap-clean proof with a non-empty ranges plan"
                    .into(),
            }),
            (Some(SwapProofKind::InUse), false) => Ok(()),
            (Some(SwapProofKind::InUse), true) => Err(CaptureError::PrefaultUnsafe {
                detail: "prefault-plan returned an empty plan with proof=swap-in-use; an empty plan requires a recognized swap-clean proof"
                    .into(),
            }),
        }
    }
}

/// Outcome of applying a pre-fault plan to the FC API.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefaultApplyOutcome {
    pub applied: bool,
    pub ranges: usize,
    pub bytes: u64,
}

fn collect_child_output(
    supervisor: &mut ProcessSupervisor,
    handle: ProcessHandle,
    stdout: &mut ChildStdout,
    stderr: &mut ChildStderr,
    timeouts: CaptureTimeouts,
    phase: &str,
    stdout_limit: usize,
) -> Result<(ExitInfo, Vec<u8>, BoundedTail), CaptureError> {
    let deadline = Instant::now() + Duration::from_millis(timeouts.prefault_ms.max(1));
    let poll_slice = Duration::from_millis(timeouts.poll_interval_ms.max(1));
    let mut out = Vec::new();
    let mut out_total = 0usize;
    let mut tail = BoundedTail::new(MAX_CAPTURE_STDERR_BYTES);
    let mut stdout_eof = false;
    let mut stderr_eof = false;
    loop {
        if !stdout_eof {
            stdout_eof = drain_stdout_available(
                stdout,
                &mut out,
                &mut out_total,
                stdout_limit,
                &format!("{phase} stdout"),
                Some(deadline),
            )?;
        }
        if !stderr_eof {
            stderr_eof = drain_stderr_available(stderr, &mut tail, Some(deadline))?;
        }
        if let Some(exit) = supervisor.reap(handle).map_err(CaptureError::from)? {
            let drain_deadline = Instant::now() + Duration::from_millis(OUTPUT_DRAIN_GRACE_MS);
            loop {
                if !stdout_eof {
                    stdout_eof = drain_stdout_available(
                        stdout,
                        &mut out,
                        &mut out_total,
                        stdout_limit,
                        &format!("{phase} stdout"),
                        Some(drain_deadline),
                    )?;
                }
                if !stderr_eof {
                    stderr_eof = drain_stderr_available(stderr, &mut tail, Some(drain_deadline))?;
                }
                if stdout_eof && stderr_eof {
                    return Ok((exit, out, tail));
                }
                let Some(remaining) = remaining_until(drain_deadline) else {
                    return Err(CaptureError::Timeout {
                        phase: phase.to_string(),
                        timeout_ms: OUTPUT_DRAIN_GRACE_MS,
                        detail: format!(
                            "post-exit output drain did not reach EOF: {}",
                            tail.lossy_string()
                        ),
                    });
                };
                std::thread::sleep(remaining.min(Duration::from_millis(2)));
            }
        }
        let Some(remaining) = remaining_until(deadline) else {
            return Err(CaptureError::Timeout {
                phase: phase.to_string(),
                timeout_ms: timeouts.prefault_ms,
                detail: tail.lossy_string(),
            });
        };
        if stdout_eof && stderr_eof {
            std::thread::sleep(remaining.min(poll_slice));
            continue;
        }
        let mut fds = [
            libc::pollfd {
                fd: if stdout_eof { -1 } else { stdout.as_raw_fd() },
                events: libc::POLLIN | libc::POLLHUP,
                revents: 0,
            },
            libc::pollfd {
                fd: if stderr_eof { -1 } else { stderr.as_raw_fd() },
                events: libc::POLLIN | libc::POLLHUP,
                revents: 0,
            },
        ];
        poll_fds(&mut fds, poll_timeout_ms(remaining, poll_slice)).map_err(|error| {
            CaptureError::Io {
                path: phase.to_string(),
                action: "poll".into(),
                reason: error.to_string(),
            }
        })?;
    }
}

fn child_spec_base(binary: &Path, work_dir: &Path) -> ProcessSpec {
    let mut spec = ProcessSpec::new(binary)
        .current_dir(work_dir)
        .stdin(StdioSpec::Null)
        .stdout(StdioSpec::Pipe)
        .stderr(StdioSpec::Pipe);
    for key in ENV_SCRUBBED {
        spec = spec.env_remove(*key);
    }
    spec
}

fn spawn_and_take_pipes(
    supervisor: &mut ProcessSupervisor,
    spec: &ProcessSpec,
    kill_grace_ms: u64,
) -> Result<(ProcessHandle, ChildStdin, ChildStdout, ChildStderr), CaptureError> {
    let handle = supervisor.spawn(spec).map_err(CaptureError::from)?;
    let result = (|| -> Result<(ChildStdin, ChildStdout, ChildStderr), CaptureError> {
        let stdin = supervisor
            .take_stdin(handle)
            .map_err(CaptureError::from)?
            .ok_or_else(|| invalid("piped child stdin missing after spawn"))?;
        let stdout = supervisor
            .take_stdout(handle)
            .map_err(CaptureError::from)?
            .ok_or_else(|| invalid("piped child stdout missing after spawn"))?;
        let stderr = supervisor
            .take_stderr(handle)
            .map_err(CaptureError::from)?
            .ok_or_else(|| invalid("piped child stderr missing after spawn"))?;
        set_nonblocking_fd(stdin.as_raw_fd()).map_err(|error| CaptureError::Io {
            path: "child stdin".into(),
            action: "set nonblocking".into(),
            reason: error.to_string(),
        })?;
        set_nonblocking_fd(stdout.as_raw_fd()).map_err(|error| CaptureError::Io {
            path: "child stdout".into(),
            action: "set nonblocking".into(),
            reason: error.to_string(),
        })?;
        set_nonblocking_fd(stderr.as_raw_fd()).map_err(|error| CaptureError::Io {
            path: "child stderr".into(),
            action: "set nonblocking".into(),
            reason: error.to_string(),
        })?;
        Ok((stdin, stdout, stderr))
    })();
    match result {
        Ok((stdin, stdout, stderr)) => Ok((handle, stdin, stdout, stderr)),
        Err(error) => {
            kill_and_reap(supervisor, handle, kill_grace_ms);
            Err(error)
        }
    }
}

fn kill_and_reap(supervisor: &mut ProcessSupervisor, handle: ProcessHandle, kill_grace_ms: u64) {
    let _ = supervisor.kill(handle, kill_grace_ms.max(1));
}

/// Strict parser for the prefault-plan stderr proof marker. The first line
/// carrying a `proof=` token decides; the token grammar is exact
/// (`proof=swap-in-use`, or `proof=swap-clean` immediately followed by
/// `scope=global|guest`). Missing, scope-less, unknown or malformed markers
/// return `None` (never a guessed outcome).
fn parse_prefault_proof_marker(stderr: &str) -> Option<SwapProofKind> {
    let line = stderr.lines().find(|line| line.contains("proof="))?;
    let tokens: Vec<&str> = line.split_whitespace().collect();
    let index = tokens.iter().position(|token| token.contains("proof="))?;
    match tokens[index] {
        "proof=swap-in-use" => Some(SwapProofKind::InUse),
        "proof=swap-clean" => match tokens.get(index + 1).copied() {
            Some("scope=global") => Some(SwapProofKind::CleanGlobal),
            Some("scope=guest") => Some(SwapProofKind::CleanGuest),
            _ => None,
        },
        _ => None,
    }
}

fn clean_prefault_outcome(
    proof: SwapProof,
    global: SwapEvidence,
    guest: Option<GuestSwapEvidence>,
    floor_mib: u64,
    started: Instant,
    stderr_log: Option<&Path>,
) -> Result<PrefaultPlanOutcome, CaptureError> {
    let detail = match (proof, guest) {
        (SwapProof::CleanGlobal, _) => format!(
            "PREFAULT-PLAN {} swap-used={}KiB swap-total={}KiB floor={floor_mib}MiB \
             ({PREFAULT_SWAP_FLOOR_MIB_ENV}) — Runtime in-process global proof; census not required",
            proof.marker(),
            global.used_kib(),
            global.total_kib,
        ),
        (SwapProof::CleanGuest, Some(guest)) => format!(
            "PREFAULT-PLAN {} swap-used={}KiB guest-swap={}KiB guest-vmas={} \
             floor={floor_mib}MiB ({PREFAULT_SWAP_FLOOR_MIB_ENV}) — Runtime in-process guest proof; census not required",
            proof.marker(),
            global.used_kib(),
            guest.swap_kib,
            guest.vmas,
        ),
        _ => {
            return Err(CaptureError::PrefaultUnsafe {
                detail: "internal clean-prefault outcome lacks its required proof scope".into(),
            })
        }
    };
    if let Some(path) = stderr_log {
        let mut tail = BoundedTail::new(MAX_CAPTURE_STDERR_BYTES);
        tail.push(detail.as_bytes());
        write_bounded_log(path, &tail);
    }
    let outcome = PrefaultPlanOutcome {
        plan: PrefaultPlanV1 { ranges: Vec::new() },
        proof: Some(proof.into()),
        stderr_tail: detail,
        elapsed_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
    };
    outcome.validate_proof_rules()?;
    Ok(outcome)
}

/// Run the complete parented-Diff pre-fault census (`memsnap prefault-plan`)
/// with identity-bound memfd / maps / pagemap / smaps inherited by the child.
/// Any failure is fail-closed `PrefaultUnsafe`; the process group is killed
/// and reaped on timeout or error.
pub fn run_prefault_plan(request: &PrefaultRequest) -> Result<PrefaultPlanOutcome, CaptureError> {
    run_prefault_plan_impl(request, false)
}

/// Reuse the CLI's global/guest swap-clean proof in-process. A sufficient
/// proof returns the same sanctioned empty plan without spawning the census;
/// otherwise this falls through to [`run_prefault_plan`]'s complete child
/// census and size gate.
pub fn run_prefault_plan_with_clean_proof(
    request: &PrefaultRequest,
) -> Result<PrefaultPlanOutcome, CaptureError> {
    run_prefault_plan_impl(request, true)
}

fn run_prefault_plan_impl(
    request: &PrefaultRequest,
    allow_in_process_proof: bool,
) -> Result<PrefaultPlanOutcome, CaptureError> {
    if !request.identity.is_valid() {
        return Err(invalid("prefault requires a valid FC identity"));
    }
    if request.parent_manifest.is_zero() {
        return Err(invalid(
            "prefault-plan requires a parent manifest; a parentless root has no parent union",
        ));
    }
    if request.mem_size == 0 || !request.mem_size.is_multiple_of(PAGE_SIZE) {
        return Err(invalid(format!(
            "guest mem_size {} is not a non-zero multiple of {PAGE_SIZE}",
            request.mem_size
        )));
    }
    if !request.store.join("version").is_file() {
        return Err(CaptureError::PrefaultUnsafe {
            detail: format!(
                "prefault store {} has no version file",
                request.store.display()
            ),
        });
    }
    if !request.work_dir.is_dir() {
        return Err(CaptureError::PrefaultUnsafe {
            detail: format!(
                "prefault work_dir {} is not a directory",
                request.work_dir.display()
            ),
        });
    }
    let started = Instant::now();
    let map_prefault = |detail: String| CaptureError::PrefaultUnsafe { detail };
    let mut proc = if allow_in_process_proof {
        let global = read_swap_evidence(Path::new("/proc"))
            .map_err(|error| map_prefault(format!("read global swap proof: {error}")))?;
        let mut proof = decide_swap_proof(&global, None, request.options.swap_floor_mib);
        if proof == SwapProof::CleanGlobal {
            require_running(&request.identity).map_err(|error| {
                map_prefault(format!("verify clean-proof FC identity: {error}"))
            })?;
            return clean_prefault_outcome(
                proof,
                global,
                None,
                request.options.swap_floor_mib,
                started,
                request.stderr_log.as_deref(),
            );
        }
        let mut proc = BrokeredProcFds::broker(&request.identity)
            .map_err(|error| map_prefault(format!("broker proc fds: {error}")))?;
        proc.rewind_smaps()
            .map_err(|error| map_prefault(error.to_string()))?;
        let guest_proof = read_guest_smaps_swap(proc.smaps_mut(), request.mem_size)
            .map_err(|error| map_prefault(format!("read guest swap proof: {error}")))?;
        proof = decide_swap_proof(&global, Some(&guest_proof), request.options.swap_floor_mib);
        if matches!(proof, SwapProof::CleanGlobal | SwapProof::CleanGuest) {
            require_running(&request.identity).map_err(|error| {
                map_prefault(format!("verify clean-proof FC identity: {error}"))
            })?;
            return clean_prefault_outcome(
                proof,
                global,
                Some(guest_proof),
                request.options.swap_floor_mib,
                started,
                request.stderr_log.as_deref(),
            );
        }
        proc
    } else {
        BrokeredProcFds::broker(&request.identity)
            .map_err(|error| map_prefault(format!("broker proc fds: {error}")))?
    };

    // Without a clean in-process result, preserve the complete child census and size gate.
    let mut guest = BrokeredGuestMem::broker(&request.identity, request.mem_size)
        .map_err(|error| map_prefault(format!("broker guest_mem: {error}")))?;
    guest
        .rewind_maps()
        .map_err(|error| map_prefault(error.to_string()))?;
    proc.rewind_smaps()
        .map_err(|error| map_prefault(error.to_string()))?;
    let mut spec = child_spec_base(&request.memsnap_binary, &request.work_dir)
        .arg("prefault-plan")
        .arg("--firecracker")
        .arg("--pid")
        .arg(request.identity.pid.to_string())
        .arg("--memfd-fd")
        .arg(MEMFD_CHILD_FD.to_string())
        .arg("--maps-fd")
        .arg(MAPS_CHILD_FD.to_string())
        .arg("--mem-size")
        .arg(request.mem_size.to_string())
        .arg("--pagemap-fd")
        .arg(PAGEMAP_CHILD_FD.to_string())
        .arg("--smaps-fd")
        .arg(SMAPS_CHILD_FD.to_string())
        .arg("--parent-manifest")
        .arg(hash_to_hex(&request.parent_manifest))
        .arg("--store")
        .arg(&request.store);
    for parent_store in &request.parent_stores {
        spec = spec.arg("--parent-store").arg(parent_store);
    }
    spec = spec
        .env(PREFAULT_MAX_MIB_ENV, request.options.max_mib.to_string())
        .env(
            PREFAULT_SWAP_FLOOR_MIB_ENV,
            request.options.swap_floor_mib.to_string(),
        )
        .inherit_fd(guest.memfd_fd(), MEMFD_CHILD_FD)
        .inherit_fd(guest.maps_fd(), MAPS_CHILD_FD)
        .inherit_fd(proc.pagemap_fd(), PAGEMAP_CHILD_FD)
        .inherit_fd(proc.smaps_fd(), SMAPS_CHILD_FD);
    spec.stdin = StdioSpec::Pipe;
    spec.stdout = StdioSpec::Pipe;
    spec.stderr = StdioSpec::Pipe;
    let mut supervisor = ProcessSupervisor::new();
    let (handle, _stdin, mut stdout, mut stderr) =
        spawn_and_take_pipes(&mut supervisor, &spec, request.timeouts.kill_grace_ms)
            .map_err(|error| map_prefault(format!("spawn memsnap prefault-plan: {error}")))?;
    let collected = collect_child_output(
        &mut supervisor,
        handle,
        &mut stdout,
        &mut stderr,
        request.timeouts,
        "prefault-plan",
        MAX_HTTP_RESPONSE_BYTES,
    );
    let (exit, stdout_bytes, stderr_tail) = match collected {
        Ok(value) => value,
        Err(error) => {
            kill_and_reap(&mut supervisor, handle, request.timeouts.kill_grace_ms);
            let detail = format!("{error}; stderr: {}", error_stderr_hint(&error));
            return Err(map_prefault(detail));
        }
    };
    if let Some(log) = &request.stderr_log {
        write_bounded_log(log, &stderr_tail);
    }
    if !exit.success() {
        return Err(map_prefault(format!(
            "memsnap prefault-plan exited status {}: {}",
            exit.status_code(),
            stderr_tail.lossy_string()
        )));
    }
    let plan: PrefaultPlanV1 = serde_json::from_slice(&stdout_bytes).map_err(|error| {
        map_prefault(format!(
            "prefault-plan stdout is not the strict plan JSON: {error}; stdout: {}",
            String::from_utf8_lossy(&stdout_bytes[..stdout_bytes.len().min(512)])
        ))
    })?;
    plan.validate()
        .map_err(|error| map_prefault(error.to_string()))?;
    let stderr_text = stderr_tail.lossy_string();
    let proof = parse_prefault_proof_marker(&stderr_text);
    let outcome = PrefaultPlanOutcome {
        plan,
        proof,
        stderr_tail: stderr_text,
        elapsed_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
    };
    outcome.validate_proof_rules()?;
    Ok(outcome)
}

fn error_stderr_hint(error: &CaptureError) -> String {
    match error {
        CaptureError::Timeout { detail, .. }
        | CaptureError::ChildExited {
            stderr_tail: detail,
            ..
        }
        | CaptureError::ChildLost {
            stderr_tail: detail,
            ..
        }
        | CaptureError::Protocol {
            stderr_tail: detail,
            ..
        } => detail.clone(),
        other => other.to_string(),
    }
}

fn apply_prefault_plan_nonempty(
    fc_api_socket: &Path,
    plan: &PrefaultPlanV1,
    timeout_ms: u64,
) -> Result<PrefaultApplyOutcome, CaptureError> {
    let bytes: u64 = plan.ranges.iter().map(|range| range.size).sum();
    let body = serde_json::to_vec(plan).map_err(|error| CaptureError::PrefaultUnsafe {
        detail: format!("serialize prefault plan: {error}"),
    })?;
    let reply = unix_http_bounded(
        fc_api_socket,
        "PUT",
        "/vm/pre-fault-memory",
        Some(&body),
        Duration::from_millis(timeout_ms.max(1)),
        MAX_HTTP_RESPONSE_BYTES,
    )
    .map_err(|error| CaptureError::PrefaultUnsafe {
        detail: format!(
            "PUT /vm/pre-fault-memory ({}): {}",
            error.stage.label(),
            error.detail
        ),
    })?;
    if reply.status != 204 || !reply.body.is_empty() {
        return Err(CaptureError::PrefaultUnsafe {
            detail: format!("PUT /vm/pre-fault-memory: {}", http_detail(&reply)),
        });
    }
    Ok(PrefaultApplyOutcome {
        applied: true,
        ranges: plan.ranges.len(),
        bytes,
    })
}

/// Apply a non-empty pre-fault plan through `PUT /vm/pre-fault-memory` on
/// the FC API socket. The FC endpoint answers with an empty 204; any body or
/// non-204 status fails closed as `PrefaultUnsafe`. An empty plan carries no
/// proof and is rejected here; use [`apply_prefault_outcome`] with the
/// validated [`PrefaultPlanOutcome`] so a recognized swap-clean proof can
/// authorize the no-request abstention.
pub fn apply_prefault_plan(
    fc_api_socket: &Path,
    plan: &PrefaultPlanV1,
    timeout_ms: u64,
) -> Result<PrefaultApplyOutcome, CaptureError> {
    plan.validate()?;
    if plan.ranges.is_empty() {
        return Err(CaptureError::PrefaultUnsafe {
            detail: "empty prefault plan requires a recognized swap-clean proof; use apply_prefault_outcome"
                .into(),
        });
    }
    apply_prefault_plan_nonempty(fc_api_socket, plan, timeout_ms)
}

/// Apply a validated prefault-plan outcome, enforcing the recognized proof
/// outcome rules: a clean proof with an empty plan is a no-request abstention;
/// an `InUse` result must carry a non-empty plan and is applied; missing or
/// malformed proof markers and mismatched plan/proof pairs fail closed.
pub fn apply_prefault_outcome(
    fc_api_socket: &Path,
    outcome: &PrefaultPlanOutcome,
    timeout_ms: u64,
) -> Result<PrefaultApplyOutcome, CaptureError> {
    outcome.validate_proof_rules()?;
    if outcome.plan.ranges.is_empty() {
        return Ok(PrefaultApplyOutcome {
            applied: false,
            ranges: 0,
            bytes: 0,
        });
    }
    apply_prefault_plan_nonempty(fc_api_socket, &outcome.plan, timeout_ms)
}

// ---------------------------------------------------------------------------
// Manifest expectations and post-land validation
// ---------------------------------------------------------------------------

/// Shape the captured manifest must have after land.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ManifestShape {
    /// Parentless full root: dense Firecracker v3, depth 0, no parent.
    RootDense,
    /// Dense flatten Diff: dense Firecracker v3, depth 0, no parent.
    DiffDenseFlatten,
    /// Sparse Diff: Firecracker v4 linked to `parent` at parent_depth + 1.
    DiffSparse { parent: Hash },
}

/// Full expected metadata for one captured manifest: same-op manifest,
/// depth, fs_root, vmstate tail hash and page space.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestExpectation {
    pub manifest: Hash,
    pub fs_root: Hash,
    pub mem_size: u64,
    pub shape: ManifestShape,
    pub expected_depth: u32,
    pub tail_hash: Hash,
}

/// Validated manifest head + closure summary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestValidation {
    pub manifest: Hash,
    pub version: u32,
    pub depth: u32,
    pub parent: Option<Hash>,
    pub fs_root: Hash,
    pub page_count: u64,
    pub tail_hash: Hash,
    /// Locally verified records; zero when closure verification is delegated
    /// to the subsequent Repository publication.
    pub closure_records: usize,
}

impl ManifestExpectation {
    pub fn validate_shape(&self) -> Result<(), CaptureError> {
        if self.manifest.is_zero() {
            return Err(invalid("captured manifest must be non-zero"));
        }
        if self.mem_size == 0 || !self.mem_size.is_multiple_of(PAGE_SIZE) {
            return Err(invalid(format!(
                "manifest mem_size {} is not a non-zero multiple of {PAGE_SIZE}",
                self.mem_size
            )));
        }
        match self.shape {
            ManifestShape::RootDense | ManifestShape::DiffDenseFlatten => {
                if self.expected_depth != 0 {
                    return Err(invalid(format!(
                        "dense manifest {} requires depth 0, got {}",
                        mask_shape(&self.shape),
                        self.expected_depth
                    )));
                }
            }
            ManifestShape::DiffSparse { parent } => {
                if parent.is_zero() {
                    return Err(invalid("sparse Diff parent manifest must be non-zero"));
                }
                if self.expected_depth == 0 || self.expected_depth > MANIFEST_MAX_DEPTH {
                    return Err(invalid(format!(
                        "sparse Diff depth {} is outside 1..={MANIFEST_MAX_DEPTH}",
                        self.expected_depth
                    )));
                }
            }
        }
        Ok(())
    }

    pub fn expected_version(&self) -> u32 {
        match self.shape {
            ManifestShape::RootDense | ManifestShape::DiffDenseFlatten => MANIFEST_VERSION_FC,
            ManifestShape::DiffSparse { .. } => MANIFEST_VERSION_FC_SPARSE,
        }
    }
}

fn mask_shape(shape: &ManifestShape) -> &'static str {
    match shape {
        ManifestShape::RootDense => "root",
        ManifestShape::DiffDenseFlatten => "dense flatten",
        ManifestShape::DiffSparse { .. } => "sparse",
    }
}

/// Open the primary memory store and its nearest-first read-only parent
/// layers for manifest validation. Fork-child stores (primary or intermediate
/// ancestors) may not have a `mem.pack` yet; those layers are skipped while
/// duplicates/cycles across the declared chain still fail closed.
pub fn open_memory_layers_for_validation(
    store_dir: &Path,
    parent_stores: &[PathBuf],
) -> crate::Result<Vec<MemStore>> {
    let canonical = |path: &Path| -> crate::Result<PathBuf> {
        match std::fs::canonicalize(path) {
            Ok(resolved) => Ok(resolved),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::path::absolute(path).map_err(crate::CasError::Io)
            }
            Err(error) => Err(crate::CasError::Io(error)),
        }
    };
    let primary = canonical(store_dir)?;
    let mut seen = std::collections::BTreeSet::new();
    seen.insert(primary);
    for (index, parent) in parent_stores.iter().enumerate() {
        let key = canonical(parent)?;
        if !seen.insert(key) {
            return Err(crate::CasError::InvalidInput(format!(
                "memory parent layer {index} '{}' duplicates the primary store or another layer",
                parent.display()
            )));
        }
    }
    let mut layers = Vec::with_capacity(1 + parent_stores.len());
    for layer in std::iter::once(store_dir.to_path_buf()).chain(parent_stores.iter().cloned()) {
        if !layer.join("version").is_file() {
            return Err(crate::CasError::InvalidInput(format!(
                "memory layer {} is not initialized (missing version)",
                layer.display()
            )));
        }
        if !layer.join(crate::pack_store::MEM_PACK_FILE).is_file() {
            continue;
        }
        layers.push(MemStore::open_read_only(&layer)?);
    }
    if layers.is_empty() {
        return Err(crate::CasError::InvalidInput(format!(
            "no memory layer in the chain of {} has a {}",
            store_dir.display(),
            crate::pack_store::MEM_PACK_FILE
        )));
    }
    Ok(layers)
}

pub fn validate_landed_manifest(
    store_dir: &Path,
    expectation: &ManifestExpectation,
) -> Result<ManifestValidation, CaptureError> {
    validate_landed_manifest_layered(store_dir, &[], expectation)
}

/// Layered form of [`validate_landed_manifest`]: validate a landed manifest
/// in `store_dir` against its capture expectation (version/depth/parent shape,
/// fs_root, tail hash, page space, single FC block, and complete memory
/// closure with mman/mtail/chunks re-hashed and parent-chain resolution). The
/// primary child store and nearest-first read-only parent layers are opened
/// read-only (no second writer, no create/truncate). Any mismatch fails
/// closed.
pub fn validate_landed_manifest_layered(
    store_dir: &Path,
    parent_stores: &[PathBuf],
    expectation: &ManifestExpectation,
) -> Result<ManifestValidation, CaptureError> {
    validate_landed_manifest_layered_impl(store_dir, parent_stores, expectation, true)
}

/// Validate only the manifest head for a caller whose Repository publication
/// will verify the complete closure before advancing a ref.
pub fn validate_landed_manifest_for_publication_layered(
    store_dir: &Path,
    parent_stores: &[PathBuf],
    expectation: &ManifestExpectation,
) -> Result<ManifestValidation, CaptureError> {
    validate_landed_manifest_layered_impl(store_dir, parent_stores, expectation, false)
}

fn validate_landed_manifest_layered_impl(
    store_dir: &Path,
    parent_stores: &[PathBuf],
    expectation: &ManifestExpectation,
    verify_closure: bool,
) -> Result<ManifestValidation, CaptureError> {
    expectation.validate_shape()?;
    let version_path = store_dir.join("version");
    if !version_path.is_file() {
        return Err(CaptureError::Manifest {
            manifest: expectation.manifest,
            reason: format!(
                "store {} has no version file; cannot validate captured manifest",
                store_dir.display()
            ),
        });
    }
    let layers = open_memory_layers_for_validation(store_dir, parent_stores).map_err(|error| {
        CaptureError::Manifest {
            manifest: expectation.manifest,
            reason: format!("open memory store: {error}"),
        }
    })?;
    let head = memserve::manifest_head_layered(&layers[0], &layers[1..], &expectation.manifest)
    .map_err(|error| CaptureError::Manifest {
        manifest: expectation.manifest,
        reason: format!("manifest head: {error}"),
    })?;
    let expect_version = expectation.expected_version();
    if head.version != expect_version {
        return Err(CaptureError::Manifest {
            manifest: expectation.manifest,
            reason: format!(
                "manifest version {} ({}), expected version {expect_version} for {}",
                head.version,
                if head.version == MANIFEST_VERSION_FC_SPARSE {
                    "sparse"
                } else if head.version == MANIFEST_VERSION_FC {
                    "dense FC"
                } else {
                    "unexpected"
                },
                mask_shape(&expectation.shape)
            ),
        });
    }
    if head.depth != expectation.expected_depth {
        return Err(CaptureError::Manifest {
            manifest: expectation.manifest,
            reason: format!(
                "manifest depth {} does not match expected {}",
                head.depth, expectation.expected_depth
            ),
        });
    }
    match (&expectation.shape, head.parent) {
        (ManifestShape::RootDense | ManifestShape::DiffDenseFlatten, None) => {}
        (ManifestShape::RootDense | ManifestShape::DiffDenseFlatten, Some(parent)) => {
            return Err(CaptureError::Manifest {
                manifest: expectation.manifest,
                reason: format!(
                    "dense manifest must have no parent, got {}",
                    hash_to_hex(&parent)
                ),
            })
        }
        (ManifestShape::DiffSparse { parent }, Some(actual)) if actual == *parent => {}
        (ManifestShape::DiffSparse { parent }, Some(actual)) => {
            return Err(CaptureError::Manifest {
                manifest: expectation.manifest,
                reason: format!(
                    "sparse Diff parent {} != expected {}",
                    hash_to_hex(&actual),
                    hash_to_hex(parent)
                ),
            })
        }
        (ManifestShape::DiffSparse { parent }, None) => {
            return Err(CaptureError::Manifest {
                manifest: expectation.manifest,
                reason: format!(
                    "sparse Diff has no parent, expected {}",
                    hash_to_hex(parent)
                ),
            })
        }
    }
    if head.fs_root != expectation.fs_root {
        return Err(CaptureError::Manifest {
            manifest: expectation.manifest,
            reason: format!(
                "manifest fs_root {} != expected tree {}",
                hash_to_hex(&head.fs_root),
                hash_to_hex(&expectation.fs_root)
            ),
        });
    }
    if head.tail_hash != expectation.tail_hash {
        return Err(CaptureError::Manifest {
            manifest: expectation.manifest,
            reason: format!(
                "manifest tail_hash {} != expected vmstate tail {}",
                hash_to_hex(&head.tail_hash),
                hash_to_hex(&expectation.tail_hash)
            ),
        });
    }
    let want_pages = expectation.mem_size / PAGE_SIZE;
    if head.block_count != 1 || head.page_count != want_pages {
        return Err(CaptureError::Manifest {
            manifest: expectation.manifest,
            reason: format!(
                "manifest geometry blocks={} pages={} does not match single block with {want_pages} pages",
                head.block_count, head.page_count
            ),
        });
    }
    let closure_records = if verify_closure {
        let reader =
            memserve::layered_memory_reader(&layers[0], &layers[1..]).map_err(|error| {
            CaptureError::Manifest {
                manifest: expectation.manifest,
                reason: format!("memory closure layers: {error}"),
            }
        })?;
        verify_memory_closure(&reader, &[expectation.manifest]).map_err(|error| {
            CaptureError::Manifest {
                manifest: expectation.manifest,
                reason: format!("memory closure: {error}"),
            }
        })?
    } else {
        0
    };
    Ok(ManifestValidation {
        manifest: expectation.manifest,
        version: head.version,
        depth: head.depth,
        parent: head.parent,
        fs_root: head.fs_root,
        page_count: head.page_count,
        tail_hash: head.tail_hash,
        closure_records,
    })
}

fn compute_vmstate_tail_hash(vmstate: &[u8]) -> Hash {
    let mut body = (vmstate.len() as u64).to_le_bytes().to_vec();
    body.extend_from_slice(vmstate);
    object_hash(MTAIL_TAG, &body)
}

fn inspect_vmstate_file(path: &Path) -> Result<(u64, Hash), CaptureError> {
    let metadata = fs::metadata(path).map_err(|error| CaptureError::Io {
        path: path.display().to_string(),
        action: "stat vmstate".into(),
        reason: error.to_string(),
    })?;
    if !metadata.is_file() {
        return Err(invalid(format!(
            "vmstate path {} is not a regular file",
            path.display()
        )));
    }
    if metadata.len() == 0 {
        return Err(invalid(format!("vmstate file {} is empty", path.display())));
    }
    if metadata.len() > MAX_VMSTATE_BYTES {
        return Err(CaptureError::OutputOverflow {
            stream: "vmstate".into(),
            limit: MAX_VMSTATE_BYTES as usize,
            detail: format!(
                "vmstate file {} is {} bytes",
                path.display(),
                metadata.len()
            ),
        });
    }
    let mut file = File::open(path).map_err(|error| CaptureError::Io {
        path: path.display().to_string(),
        action: "open vmstate".into(),
        reason: error.to_string(),
    })?;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    (&mut file)
        .take(MAX_VMSTATE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| CaptureError::Io {
            path: path.display().to_string(),
            action: "read vmstate".into(),
            reason: error.to_string(),
        })?;
    if bytes.len() as u64 > MAX_VMSTATE_BYTES {
        return Err(CaptureError::OutputOverflow {
            stream: "vmstate".into(),
            limit: MAX_VMSTATE_BYTES as usize,
            detail: "vmstate grew past the bounded read".into(),
        });
    }
    Ok((bytes.len() as u64, compute_vmstate_tail_hash(&bytes)))
}

fn require_executable_file(path: &Path, label: &str) -> Result<(), CaptureError> {
    let metadata = fs::metadata(path).map_err(|error| CaptureError::Io {
        path: path.display().to_string(),
        action: format!("stat {label}"),
        reason: error.to_string(),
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

// ---------------------------------------------------------------------------
// Live split argument builder (root rejection of parent/dirty bitmap)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureRole {
    Root,
    Diff,
}

/// Arguments for one live `memsnap split --firecracker` invocation. The root
/// role rejects a parent manifest and a dirty bitmap by construction in
/// [`build_live_split_args`]; the Runtime v1 live boundary is deferred-land
/// only (`--incremental --defer-land`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveSplitArgsRequest {
    pub role: CaptureRole,
    pub identity: FcProcessIdentity,
    pub mem_size: u64,
    pub vmstate: PathBuf,
    pub store: PathBuf,
    /// Nearest-first read-only parent memory layers (nested fork chain).
    pub parent_stores: Vec<PathBuf>,
    pub fs_root: Hash,
    pub parent_manifest: Option<Hash>,
    pub dirty_bitmap: Option<PathBuf>,
    pub incremental: bool,
    pub defer_land: bool,
    pub hash_threads: Option<u32>,
    pub maps_fd: Option<RawFd>,
}

pub fn build_live_split_args(
    request: &LiveSplitArgsRequest,
) -> Result<Vec<OsString>, CaptureError> {
    if !request.identity.is_valid() {
        return Err(invalid("live split requires a valid FC identity"));
    }
    if request.mem_size == 0 || !request.mem_size.is_multiple_of(PAGE_SIZE) {
        return Err(invalid(format!(
            "live split mem_size {} is not a non-zero multiple of {PAGE_SIZE}",
            request.mem_size
        )));
    }
    if !request.incremental || !request.defer_land {
        return Err(invalid(
            "live capture boundary requires --live --incremental --defer-land; synchronous land is outside Runtime v1",
        ));
    }
    match request.role {
        CaptureRole::Root => {
            if request.parent_manifest.is_some() {
                return Err(invalid(
                    "parentless root capture must not carry --parent-manifest",
                ));
            }
            if request.dirty_bitmap.is_some() {
                return Err(invalid(
                    "parentless root capture must not carry --dirty-bitmap (root present set is the mincore superset inside the verified proof interval)",
                ));
            }
        }
        CaptureRole::Diff => {
            if request.parent_manifest.is_none() {
                return Err(invalid("parented Diff capture requires --parent-manifest"));
            }
        }
    }
    if let Some(threads) = request.hash_threads {
        if threads == 0 {
            return Err(invalid("--hash-threads must be >= 1"));
        }
    }
    if let Some(fd) = request.maps_fd {
        if fd < 3 {
            return Err(invalid(format!("--maps-fd target {fd} must be >= 3")));
        }
    }
    let mut args: Vec<OsString> = Vec::new();
    macro_rules! push_arg {
        ($value:expr) => {
            args.push(OsString::from($value));
        };
    }
    push_arg!("split");
    push_arg!("--firecracker");
    push_arg!("--live");
    push_arg!("--pid");
    args.push(OsString::from(request.identity.pid.to_string()));
    push_arg!("--memfd-fd");
    args.push(OsString::from(MEMFD_CHILD_FD.to_string()));
    if let Some(fd) = request.maps_fd {
        push_arg!("--maps-fd");
        args.push(OsString::from(fd.to_string()));
    }
    push_arg!("--mem-size");
    args.push(OsString::from(request.mem_size.to_string()));
    push_arg!("--vmstate");
    args.push(request.vmstate.as_os_str().to_os_string());
    push_arg!("--store");
    args.push(request.store.as_os_str().to_os_string());
    if !request.parent_stores.is_empty() && request.parent_manifest.is_none() {
        return Err(invalid(
            "--parent-store requires --parent-manifest (the layered parent is read for parent-manifest resolution)",
        ));
    }
    for parent_store in &request.parent_stores {
        if parent_store.as_os_str().is_empty() {
            return Err(invalid("--parent-store path must not be empty"));
        }
        push_arg!("--parent-store");
        args.push(parent_store.as_os_str().to_os_string());
    }
    push_arg!("--fs-root");
    args.push(OsString::from(hash_to_hex(&request.fs_root)));
    push_arg!("--incremental");
    if let Some(parent) = &request.parent_manifest {
        push_arg!("--parent-manifest");
        args.push(OsString::from(hash_to_hex(parent)));
    }
    if let Some(dirty) = &request.dirty_bitmap {
        push_arg!("--dirty-bitmap");
        args.push(dirty.as_os_str().to_os_string());
    }
    push_arg!("--defer-land");
    if let Some(threads) = request.hash_threads {
        push_arg!("--hash-threads");
        args.push(OsString::from(threads.to_string()));
    }
    Ok(args)
}

fn parent_depth_for_shape(
    store_dir: &Path,
    parent_stores: &[PathBuf],
    parent_manifest: &Hash,
    mem_size: u64,
    shape: DiffManifestShape,
) -> Result<(ManifestShape, u32), CaptureError> {
    if parent_manifest.is_zero() {
        return Err(invalid("parent manifest must be non-zero"));
    }
    let version_path = store_dir.join("version");
    if !version_path.is_file() {
        return Err(invalid(format!(
            "store {} has no version file",
            store_dir.display()
        )));
    }
    let layers = open_memory_layers_for_validation(store_dir, parent_stores).map_err(|error| {
        CaptureError::Manifest {
            manifest: *parent_manifest,
            reason: format!("open store for parent head: {error}"),
        }
    })?;
    let head = memserve::manifest_head_layered(&layers[0], &layers[1..], parent_manifest).map_err(
        |error| CaptureError::Manifest {
        manifest: *parent_manifest,
        reason: format!("parent manifest head: {error}"),
        },
    )?;
    if !head.is_fc() {
        return Err(invalid("parent manifest is not a firecracker snapshot"));
    }
    if head.block_count != 1 {
        return Err(invalid(
            "parent manifest is not the firecracker single-block shape",
        ));
    }
    let want_pages = mem_size / PAGE_SIZE;
    if head.page_count != want_pages {
        return Err(invalid(format!(
            "parent manifest page space ({} pages) does not match mem_size ({want_pages} pages)",
            head.page_count
        )));
    }
    match shape {
        DiffManifestShape::Sparse => {
            let depth = head
                .depth
                .checked_add(1)
                .ok_or_else(|| invalid("sparse Diff depth overflows"))?;
            if depth > MANIFEST_MAX_DEPTH {
                return Err(invalid(format!(
                    "sparse Diff depth {depth} exceeds the {MANIFEST_MAX_DEPTH} manifest cap; flatten/full first"
                )));
            }
            Ok((
                ManifestShape::DiffSparse {
                    parent: *parent_manifest,
                },
                depth,
            ))
        }
        DiffManifestShape::DenseFlatten => Ok((ManifestShape::DiffDenseFlatten, 0)),
    }
}

// ---------------------------------------------------------------------------
// Protocol pipes, deferred capture child and artifact ownership
// ---------------------------------------------------------------------------

enum WaitFailure {
    Exited {
        exit: ExitInfo,
        stderr_tail: String,
    },
    Timeout {
        detail: String,
    },
    Protocol {
        detail: String,
        stderr_tail: String,
    },
    Overflow {
        stream: String,
        limit: usize,
        detail: String,
    },
    Process(ProcessError),
    Io {
        detail: String,
    },
}

impl WaitFailure {
    fn stderr_tail(&self) -> String {
        match self {
            WaitFailure::Exited { stderr_tail, .. } | WaitFailure::Protocol { stderr_tail, .. } => {
                stderr_tail.clone()
            }
            WaitFailure::Timeout { detail } | WaitFailure::Io { detail } => detail.clone(),
            WaitFailure::Overflow { detail, .. } => detail.clone(),
            WaitFailure::Process(error) => error.to_string(),
        }
    }
}

fn drain_stdout_available(
    stdout: &mut ChildStdout,
    pending: &mut Vec<u8>,
    total: &mut usize,
    max_total: usize,
    stream: &str,
    deadline: Option<Instant>,
) -> Result<bool, CaptureError> {
    let mut buf = [0u8; 8192];
    let mut drained = 0usize;
    loop {
        if let Some(deadline) = deadline {
            if Instant::now() >= deadline {
                return Ok(false);
            }
        }
        if drained >= MAX_DRAIN_BYTES_PER_PASS {
            return Ok(false);
        }
        match stdout.read(&mut buf) {
            Ok(0) => return Ok(true),
            Ok(n) => {
                drained += n;
                *total = total.saturating_add(n);
                if *total > max_total {
                    return Err(CaptureError::OutputOverflow {
                        stream: stream.to_string(),
                        limit: max_total,
                        detail: "protocol stdout exceeded the bounded read ceiling".into(),
                    });
                }
                pending.extend_from_slice(&buf[..n]);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(CaptureError::Io {
                    path: stream.to_string(),
                    action: "read".into(),
                    reason: error.to_string(),
                })
            }
        }
    }
}

fn drain_stderr_available(
    stderr: &mut ChildStderr,
    tail: &mut BoundedTail,
    deadline: Option<Instant>,
) -> Result<bool, CaptureError> {
    let mut buf = [0u8; 8192];
    let mut drained = 0usize;
    loop {
        if let Some(deadline) = deadline {
            if Instant::now() >= deadline {
                return Ok(false);
            }
        }
        if drained >= MAX_DRAIN_BYTES_PER_PASS {
            return Ok(false);
        }
        match stderr.read(&mut buf) {
            Ok(0) => return Ok(true),
            Ok(n) => {
                drained += n;
                tail.push(&buf[..n]);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(CaptureError::Io {
                    path: "capture stderr".into(),
                    action: "read".into(),
                    reason: error.to_string(),
                })
            }
        }
    }
}

fn extract_protocol_line(
    pending: &mut Vec<u8>,
    max_line: usize,
    phase: &str,
) -> Result<Option<Vec<u8>>, WaitFailure> {
    if let Some(pos) = pending.iter().position(|&byte| byte == b'\n') {
        if pos > max_line {
            return Err(WaitFailure::Overflow {
                stream: format!("{phase} stdout line"),
                limit: max_line,
                detail: format!("protocol line of {pos} bytes exceeds {max_line}"),
            });
        }
        let mut line: Vec<u8> = pending.drain(..=pos).collect();
        line.pop();
        return Ok(Some(line));
    }
    if pending.len() > max_line {
        return Err(WaitFailure::Overflow {
            stream: format!("{phase} stdout line"),
            limit: max_line,
            detail: format!(
                "unterminated protocol line of {} bytes exceeds {max_line}",
                pending.len()
            ),
        });
    }
    Ok(None)
}

fn parse_protocol_hash_line(line: &[u8], keyword: &str, _phase: &str) -> Result<Hash, WaitFailure> {
    let text = std::str::from_utf8(line).map_err(|error| WaitFailure::Protocol {
        detail: format!("non-UTF-8 protocol line: {error}"),
        stderr_tail: String::new(),
    })?;
    let prefix = format!("{keyword} ");
    let rest = text
        .strip_prefix(&prefix)
        .ok_or_else(|| WaitFailure::Protocol {
            detail: format!("expected {keyword:?} line, got {:?}", line),
            stderr_tail: String::new(),
        })?;
    if rest.is_empty() || rest.chars().any(char::is_whitespace) {
        return Err(WaitFailure::Protocol {
            detail: format!("malformed {keyword} hash token in {:?}", line),
            stderr_tail: String::new(),
        });
    }
    let hash = hex_to_hash_strict(rest).ok_or_else(|| WaitFailure::Protocol {
        detail: format!("{keyword} hash is not 64 hex chars in {:?}", line),
        stderr_tail: String::new(),
    })?;
    if hash.is_zero() {
        return Err(WaitFailure::Protocol {
            detail: format!("{keyword} hash must be non-zero"),
            stderr_tail: String::new(),
        });
    }
    Ok(hash)
}

#[allow(clippy::too_many_arguments)]
fn wait_for_protocol_hash_line(
    supervisor: &mut ProcessSupervisor,
    handle: ProcessHandle,
    stdout: &mut ChildStdout,
    stderr: &mut ChildStderr,
    pending: &mut Vec<u8>,
    stdout_total: &mut usize,
    stderr_tail: &mut BoundedTail,
    keyword: &str,
    timeout: Duration,
    phase: &str,
    timeouts: CaptureTimeouts,
) -> Result<Hash, WaitFailure> {
    let deadline = Instant::now() + timeout;
    let poll_slice = Duration::from_millis(timeouts.poll_interval_ms.max(1));
    let mut stdout_eof = false;
    let mut stderr_eof = false;
    loop {
        if !stdout_eof {
            match drain_stdout_available(
                stdout,
                pending,
                stdout_total,
                MAX_CAPTURE_STDOUT_BYTES,
                &format!("{phase} stdout"),
                Some(deadline),
            ) {
                Ok(eof) => stdout_eof = eof,
                Err(CaptureError::OutputOverflow {
                    stream,
                    limit,
                    detail,
                }) => {
                    return Err(WaitFailure::Overflow {
                        stream,
                        limit,
                        detail,
                    })
                }
                Err(other) => {
                    return Err(WaitFailure::Io {
                        detail: format!("{other}; stderr: {}", stderr_tail.lossy_string()),
                    })
                }
            }
            match extract_protocol_line(pending, MAX_CAPTURE_LINE_BYTES, phase) {
                Ok(Some(line)) => match parse_protocol_hash_line(&line, keyword, phase) {
                    Ok(hash) => return Ok(hash),
                    Err(WaitFailure::Protocol { detail, .. }) => {
                        return Err(WaitFailure::Protocol {
                            detail,
                            stderr_tail: stderr_tail.lossy_string(),
                        })
                    }
                    Err(other) => return Err(other),
                },
                Ok(None) => {}
                Err(WaitFailure::Protocol { detail, .. }) => {
                    return Err(WaitFailure::Protocol {
                        detail,
                        stderr_tail: stderr_tail.lossy_string(),
                    })
                }
                Err(other) => return Err(other),
            }
        }
        if !stderr_eof {
            match drain_stderr_available(stderr, stderr_tail, Some(deadline)) {
                Ok(eof) => stderr_eof = eof,
                Err(other) => {
                    return Err(WaitFailure::Io {
                        detail: other.to_string(),
                    })
                }
            }
        }
        if let Some(exit) = supervisor.reap(handle).map_err(WaitFailure::Process)? {
            let drain_deadline =
                Instant::now() + Duration::from_millis(OUTPUT_DRAIN_GRACE_MS.min(100));
            let _ = drain_stdout_available(
                stdout,
                pending,
                stdout_total,
                MAX_CAPTURE_STDOUT_BYTES,
                &format!("{phase} stdout"),
                Some(drain_deadline),
            );
            let _ = drain_stderr_available(stderr, stderr_tail, Some(drain_deadline));
            if let Ok(Some(line)) = extract_protocol_line(pending, MAX_CAPTURE_LINE_BYTES, phase) {
                match parse_protocol_hash_line(&line, keyword, phase) {
                    Ok(hash) => return Ok(hash),
                    Err(WaitFailure::Protocol { detail, .. }) => {
                        return Err(WaitFailure::Protocol {
                            detail,
                            stderr_tail: stderr_tail.lossy_string(),
                        })
                    }
                    Err(other) => return Err(other),
                }
            }
            return Err(WaitFailure::Exited {
                exit,
                stderr_tail: stderr_tail.lossy_string(),
            });
        }
        let Some(remaining) = remaining_until(deadline) else {
            return Err(WaitFailure::Timeout {
                detail: stderr_tail.lossy_string(),
            });
        };
        if stdout_eof && stderr_eof {
            std::thread::sleep(remaining.min(poll_slice));
            continue;
        }
        let mut fds = [
            libc::pollfd {
                fd: if stdout_eof { -1 } else { stdout.as_raw_fd() },
                events: libc::POLLIN | libc::POLLHUP,
                revents: 0,
            },
            libc::pollfd {
                fd: if stderr_eof { -1 } else { stderr.as_raw_fd() },
                events: libc::POLLIN | libc::POLLHUP,
                revents: 0,
            },
        ];
        poll_fds(&mut fds, poll_timeout_ms(remaining, poll_slice)).map_err(|error| {
            WaitFailure::Io {
                detail: format!("poll child pipes: {error}"),
            }
        })?;
    }
}

fn send_child_line(
    stdin: &mut ChildStdin,
    line: &str,
    timeout: Duration,
    phase: &str,
) -> Result<(), CaptureError> {
    let deadline = Instant::now() + timeout;
    let bytes = line.as_bytes();
    let mut written = 0usize;
    while written < bytes.len() {
        match stdin.write(&bytes[written..]) {
            Ok(0) => {
                return Err(CaptureError::ChildLost {
                    phase: phase.to_string(),
                    detail: "child stdin write returned 0".into(),
                    stderr_tail: String::new(),
                })
            }
            Ok(n) => written += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let Some(remaining) = remaining_until(deadline) else {
                    return Err(CaptureError::Timeout {
                        phase: phase.to_string(),
                        timeout_ms: timeout.as_millis().min(u64::MAX as u128) as u64,
                        detail: "timed out writing child stdin".into(),
                    });
                };
                let mut pfd = libc::pollfd {
                    fd: stdin.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                poll_fds(
                    std::slice::from_mut(&mut pfd),
                    poll_timeout_ms(remaining, remaining),
                )
                .map_err(|error| CaptureError::Io {
                    path: format!("{phase} stdin"),
                    action: "poll".into(),
                    reason: error.to_string(),
                })?;
            }
            Err(error) => {
                return Err(CaptureError::ChildLost {
                    phase: phase.to_string(),
                    detail: format!("child stdin write failed: {error}"),
                    stderr_tail: String::new(),
                })
            }
        }
    }
    Ok(())
}

fn remove_file_if_exists(path: &Path) {
    let _ = fs::remove_file(path);
}

/// Deferred live capture lifecycle states.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureState {
    Captured,
    Landed,
    Discarded,
    Uncertain,
    Failed,
}

/// Metadata binding one captured manifest to its operation, expected shape,
/// fs_root, vmstate tail and (for a root) its verified proof interval.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapturedArtifactMeta {
    pub operation_id: OperationId,
    pub fc_identity: FcProcessIdentity,
    pub child_identity: FcProcessIdentity,
    pub manifest: Hash,
    pub manifest_depth: u32,
    pub shape: ManifestShape,
    pub fs_root: Hash,
    pub tail_hash: Hash,
    pub mem_size: u64,
    pub store: PathBuf,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parent_stores: Vec<PathBuf>,
    pub vmstate: PathBuf,
    pub capture_started_ns: u64,
    pub capture_finished_ns: u64,
    pub root_interval: Option<RootProofInterval>,
}

impl CapturedArtifactMeta {
    pub fn artifact_ref(&self) -> CapturedArtifactRef {
        CapturedArtifactRef {
            operation_id: self.operation_id.clone(),
            manifest: self.manifest,
            manifest_depth: self.manifest_depth,
        }
    }

    pub fn expectation(&self) -> ManifestExpectation {
        ManifestExpectation {
            manifest: self.manifest,
            fs_root: self.fs_root,
            mem_size: self.mem_size,
            shape: self.shape.clone(),
            expected_depth: self.manifest_depth,
            tail_hash: self.tail_hash,
        }
    }
}

/// Receipt for a completed deferred land.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LandReceipt {
    pub operation_id: OperationId,
    pub manifest: Hash,
    pub manifest_depth: u32,
    pub version: u32,
    pub parent: Option<Hash>,
    pub fs_root: Hash,
    pub tail_hash: Hash,
    pub page_count: u64,
    pub closure_records: usize,
    pub forced: bool,
    pub root_interval: Option<RootProofInterval>,
    pub child_exit: ExitInfo,
    pub capture_us: u64,
    pub land_us: u64,
}

/// Outcome of a safe pre-land abort/discard (the store is never mutated by
/// an abort; the captured manifest is never landed).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbortOutcome {
    pub operation_id: OperationId,
    pub manifest: Hash,
    pub already_exited: bool,
    pub already_discarded: bool,
    pub forced_kill: bool,
    pub exit: Option<ExitInfo>,
    pub store_mutated: bool,
}

struct LiveCaptureStart {
    role: CaptureRole,
    operation_id: OperationId,
    fc_identity: FcProcessIdentity,
    mem_size: u64,
    fs_root: Hash,
    vmstate: PathBuf,
    store: PathBuf,
    memsnap_binary: PathBuf,
    work_dir: PathBuf,
    parent_manifest: Option<Hash>,
    parent_stores: Vec<PathBuf>,
    dirty_bitmap: Option<PathBuf>,
    dirty_bitmap_cleanup: Option<PathBuf>,
    shape: ManifestShape,
    expected_depth: u32,
    tail_hash: Hash,
    root_interval: Option<RootProofInterval>,
    capture_started_ns: u64,
    capture_started: Instant,
    timeouts: CaptureTimeouts,
    hash_threads: Option<u32>,
    sparse_env: bool,
    stderr_log: Option<PathBuf>,
}

/// Owned deferred `memsnap` capture child and its artifact metadata. The
/// child mutates the store only when [`DeferredLiveCapture::land`] or
/// [`DeferredLiveCapture::force_land`] is explicitly called; dropping an
/// unlanded capture sends a safe abort (never EOF-triggered land) and kills
/// the process group before closing stdin.
pub struct DeferredLiveCapture {
    supervisor: ProcessSupervisor,
    handle: ProcessHandle,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
    stderr: ChildStderr,
    stdout_pending: Vec<u8>,
    stdout_total: usize,
    stderr_tail: BoundedTail,
    meta: CapturedArtifactMeta,
    state: CaptureState,
    land_requested: bool,
    vm_resumed_at_ns: Option<u64>,
    timeouts: CaptureTimeouts,
    stderr_log: Option<PathBuf>,
    capture_us: u64,
}

impl DeferredLiveCapture {
    pub fn artifact_ref(&self) -> CapturedArtifactRef {
        self.meta.artifact_ref()
    }

    pub fn meta(&self) -> &CapturedArtifactMeta {
        &self.meta
    }

    pub fn state(&self) -> CaptureState {
        self.state
    }

    pub fn child_identity(&self) -> FcProcessIdentity {
        self.meta.child_identity
    }

    pub fn fc_identity(&self) -> FcProcessIdentity {
        self.meta.fc_identity
    }

    pub fn stderr_tail(&self) -> String {
        self.stderr_tail.lossy_string()
    }

    pub fn capture_us(&self) -> u64 {
        self.capture_us
    }

    pub fn vm_resumed_at_ns(&self) -> Option<u64> {
        self.vm_resumed_at_ns
    }

    /// Record that the caller resumed the VM after capture (and, for a root,
    /// after the post-capture proof). Land/force-land require this marker.
    pub fn mark_vm_resumed(&mut self, resumed_at_ns: u64) -> Result<(), CaptureError> {
        if self.state != CaptureState::Captured {
            return Err(state_error(format!(
                "cannot mark VM resumed in capture state {:?}",
                self.state
            )));
        }
        if self.vm_resumed_at_ns.is_some() {
            return Err(state_error("VM resume was already marked"));
        }
        self.vm_resumed_at_ns = Some(resumed_at_ns);
        Ok(())
    }

    fn set_root_interval(&mut self, interval: RootProofInterval) {
        self.meta.root_interval = Some(interval);
    }

    fn check_expected(&self, expected: &CapturedArtifactRef) -> Result<(), CaptureError> {
        expected
            .validate()
            .map_err(|error| invalid(format!("expected captured artifact invalid: {error}")))?;
        if expected.operation_id != self.meta.operation_id {
            return Err(CaptureError::OperationIdMismatch {
                expected: self.meta.operation_id.clone(),
                actual: expected.operation_id.clone(),
            });
        }
        if expected.manifest != self.meta.manifest {
            return Err(CaptureError::ManifestMismatch {
                expected: self.meta.manifest,
                actual: expected.manifest,
            });
        }
        if expected.manifest_depth != self.meta.manifest_depth {
            return Err(CaptureError::DepthMismatch {
                expected: self.meta.manifest_depth,
                actual: expected.manifest_depth,
            });
        }
        Ok(())
    }

    fn drain_available(&mut self, deadline: Option<Instant>) -> Result<(), CaptureError> {
        let _ = drain_stdout_available(
            &mut self.stdout,
            &mut self.stdout_pending,
            &mut self.stdout_total,
            MAX_CAPTURE_STDOUT_BYTES,
            "capture stdout",
            deadline,
        )?;
        let _ = drain_stderr_available(&mut self.stderr, &mut self.stderr_tail, deadline)?;
        Ok(())
    }

    fn drain_to_eof(&mut self, deadline: Instant, phase: &str) -> Result<(), CaptureError> {
        loop {
            let stdout_eof = drain_stdout_available(
                &mut self.stdout,
                &mut self.stdout_pending,
                &mut self.stdout_total,
                MAX_CAPTURE_STDOUT_BYTES,
                "capture stdout",
                Some(deadline),
            )?;
            let stderr_eof =
                drain_stderr_available(&mut self.stderr, &mut self.stderr_tail, Some(deadline))?;
            if stdout_eof && stderr_eof {
                return Ok(());
            }
            let Some(remaining) = remaining_until(deadline) else {
                return Err(CaptureError::PostFetchUncertain {
                    phase: phase.to_string(),
                    detail: "capture child output pipes did not reach EOF within the bounded drain deadline"
                        .into(),
                });
            };
            std::thread::sleep(remaining.min(Duration::from_millis(2)));
        }
    }

    fn stdout_contains_landed(&self) -> bool {
        self.stdout_pending
            .windows(b"landed ".len())
            .any(|window| window == b"landed ")
    }

    fn force_cleanup_child(&mut self) -> Result<Option<ExitInfo>, CaptureError> {
        let outcome = self
            .supervisor
            .kill(self.handle, self.timeouts.kill_grace_ms.max(1))
            .map_err(CaptureError::from)?;
        let drain_deadline = Instant::now() + Duration::from_millis(OUTPUT_DRAIN_GRACE_MS.min(100));
        let _ = self.drain_available(Some(drain_deadline));
        self.stdin.take();
        Ok(Some(outcome.exit))
    }

    fn write_stderr_log(&self) {
        if let Some(log) = &self.stderr_log {
            write_bounded_log(log, &self.stderr_tail);
        }
    }

    /// Explicit deferred land: waits for `landed <captured>`, exits, then
    /// validates the landed manifest's version/depth/fs_root/tail/closure in
    /// the store. Any post-request loss/timeout/mismatch fails closed; the
    /// store is never reported landed without full validation.
    pub fn land(
        &mut self,
        expected: &CapturedArtifactRef,
        timeout_ms: Option<u64>,
    ) -> Result<LandReceipt, CaptureError> {
        self.land_internal(expected, timeout_ms, false, true)
    }

    /// Land before an immediate Repository publication. The publication must
    /// complete the full closure check before advancing a ref.
    pub(crate) fn land_for_publication(
        &mut self,
        expected: &CapturedArtifactRef,
        timeout_ms: Option<u64>,
    ) -> Result<LandReceipt, CaptureError> {
        self.land_internal(expected, timeout_ms, false, false)
    }

    /// Explicit boundary force-land (same protocol and validation as
    /// [`DeferredLiveCapture::land`], marked `forced` in the receipt). It is
    /// only legal from the live `Captured` state for the same operation
    /// artifact; a lost child or uncertain land still fails closed.
    pub fn force_land(
        &mut self,
        expected: &CapturedArtifactRef,
        timeout_ms: Option<u64>,
    ) -> Result<LandReceipt, CaptureError> {
        self.land_internal(expected, timeout_ms, true, true)
    }

    fn land_internal(
        &mut self,
        expected: &CapturedArtifactRef,
        timeout_ms: Option<u64>,
        forced: bool,
        verify_closure: bool,
    ) -> Result<LandReceipt, CaptureError> {
        if self.state != CaptureState::Captured {
            return Err(state_error(format!(
                "land requires Captured state, got {:?}",
                self.state
            )));
        }
        if self.land_requested {
            return Err(state_error("land was already requested for this capture"));
        }
        self.check_expected(expected)?;
        if self.vm_resumed_at_ns.is_none() {
            return Err(state_error(
                "VM resume must be marked before land (resume/fence order)",
            ));
        }
        if let Some(exit) = self
            .supervisor
            .reap(self.handle)
            .map_err(CaptureError::from)?
        {
            let drain_deadline =
                Instant::now() + Duration::from_millis(OUTPUT_DRAIN_GRACE_MS.min(100));
            let _ = self.drain_available(Some(drain_deadline));
            self.stdin.take();
            self.state = CaptureState::Failed;
            self.write_stderr_log();
            return Err(CaptureError::ChildLost {
                phase: "land-before-request".into(),
                detail: format!(
                    "capture child exited with status {} before land was requested",
                    exit.status_code()
                ),
                stderr_tail: self.stderr_tail.lossy_string(),
            });
        }
        self.land_requested = true;
        let started = Instant::now();
        let timeout = Duration::from_millis(timeout_ms.unwrap_or(self.timeouts.land_ms).max(1));
        let deadline = started + timeout;
        if let Some(stdin) = self.stdin.as_mut() {
            if let Err(error) = send_child_line(stdin, "land\n", timeout, "land-send") {
                let _ = self.force_cleanup_child();
                self.stdin.take();
                self.state = CaptureState::Uncertain;
                self.write_stderr_log();
                return Err(match error {
                    CaptureError::ChildLost { phase, detail, .. } => CaptureError::ChildLost {
                        phase,
                        detail,
                        stderr_tail: self.stderr_tail.lossy_string(),
                    },
                    other => CaptureError::PostFetchUncertain {
                        phase: "land-send".into(),
                        detail: format!("could not send land trigger: {other}"),
                    },
                });
            }
        } else {
            self.state = CaptureState::Uncertain;
            return Err(state_error("capture child stdin is not available"));
        }
        let remaining = remaining_until(deadline).unwrap_or(Duration::from_millis(1));
        let wait = wait_for_protocol_hash_line(
            &mut self.supervisor,
            self.handle,
            &mut self.stdout,
            &mut self.stderr,
            &mut self.stdout_pending,
            &mut self.stdout_total,
            &mut self.stderr_tail,
            "landed",
            remaining,
            "land",
            self.timeouts,
        );
        let landed_hash = match wait {
            Ok(hash) => hash,
            Err(failure) => {
                let stderr_tail = failure.stderr_tail();
                let _ = self.force_cleanup_child();
                self.stdin.take();
                self.state = CaptureState::Uncertain;
                self.write_stderr_log();
                return match failure {
                    WaitFailure::Timeout { detail } => Err(CaptureError::PostFetchUncertain {
                        phase: "land".into(),
                        detail: format!(
                            "timed out waiting for landed line; process group killed: {detail}"
                        ),
                    }),
                    WaitFailure::Exited { exit, .. } => {
                        if exit.success() {
                            Err(CaptureError::PostFetchUncertain {
                                phase: "land".into(),
                                detail: "child exited 0 without a landed line".into(),
                            })
                        } else {
                            self.state = CaptureState::Failed;
                            Err(CaptureError::LandFailed {
                                manifest: self.meta.manifest,
                                detail: format!(
                                    "child exited status {} before landed line: {stderr_tail}",
                                    exit.status_code()
                                ),
                                store_consistent: true,
                            })
                        }
                    }
                    WaitFailure::Process(error) => Err(CaptureError::Process { error }),
                    WaitFailure::Protocol { detail, .. } => Err(CaptureError::PostFetchUncertain {
                        phase: "land".into(),
                        detail: format!("protocol error waiting for landed line: {detail}"),
                    }),
                    WaitFailure::Overflow { stream, limit, .. } => {
                        Err(CaptureError::PostFetchUncertain {
                            phase: "land".into(),
                            detail: format!(
                                "post-land {stream} exceeded {limit} bytes while waiting for landed"
                            ),
                        })
                    }
                    WaitFailure::Io { detail } => Err(CaptureError::PostFetchUncertain {
                        phase: "land".into(),
                        detail: format!("I/O error waiting for landed line: {detail}"),
                    }),
                };
            }
        };
        if landed_hash != self.meta.manifest {
            let _ = self.force_cleanup_child();
            self.stdin.take();
            self.state = CaptureState::Uncertain;
            self.write_stderr_log();
            return Err(CaptureError::ManifestMismatch {
                expected: self.meta.manifest,
                actual: landed_hash,
            });
        }
        let exit_remaining = remaining_until(deadline).unwrap_or(Duration::from_millis(1));
        let exit = match self.supervisor.wait_exit(self.handle, exit_remaining) {
            Ok(Some(exit)) => exit,
            Ok(None) => {
                let _ = self.force_cleanup_child();
                self.stdin.take();
                self.state = CaptureState::Uncertain;
                self.write_stderr_log();
                return Err(CaptureError::PostFetchUncertain {
                    phase: "land".into(),
                    detail: "timed out waiting for capture child exit after landed line; process group killed"
                        .into(),
                });
            }
            Err(error) => {
                let _ = self.force_cleanup_child();
                self.stdin.take();
                self.state = CaptureState::Uncertain;
                self.write_stderr_log();
                return Err(CaptureError::Process { error });
            }
        };
        let drain_deadline = Instant::now() + Duration::from_millis(OUTPUT_DRAIN_GRACE_MS);
        if let Err(error) = self.drain_to_eof(drain_deadline, "land") {
            self.stdin.take();
            self.state = CaptureState::Uncertain;
            self.write_stderr_log();
            return Err(error);
        }
        self.stdin.take();
        if !self
            .stdout_pending
            .iter()
            .all(|byte| byte.is_ascii_whitespace())
        {
            self.state = CaptureState::Uncertain;
            self.write_stderr_log();
            return Err(CaptureError::PostFetchUncertain {
                phase: "land".into(),
                detail: format!(
                    "unexpected trailing stdout after landed line: {:?}",
                    String::from_utf8_lossy(&self.stdout_pending)
                ),
            });
        }
        if !exit.success() {
            self.state = CaptureState::Failed;
            self.write_stderr_log();
            return Err(CaptureError::LandFailed {
                manifest: self.meta.manifest,
                detail: format!(
                    "capture child exited status {} after landed line: {}",
                    exit.status_code(),
                    self.stderr_tail.lossy_string()
                ),
                store_consistent: true,
            });
        }
        let validation_started = Instant::now();
        let validation = match if verify_closure {
            validate_landed_manifest_layered(
                &self.meta.store,
                &self.meta.parent_stores,
                &self.meta.expectation(),
            )
        } else {
            validate_landed_manifest_for_publication_layered(
                &self.meta.store,
                &self.meta.parent_stores,
                &self.meta.expectation(),
            )
        } {
            Ok(validation) => validation,
            Err(error) => {
                self.state = CaptureState::Failed;
                self.write_stderr_log();
                return Err(error);
            }
        };
        if std::env::var_os("AGENTVFS_RUNTIME_PROFILE").is_some_and(|value| value == "1") {
            eprintln!(
                "agentvfs-profile runtime land wait_us={} validate_us={}",
                started
                    .elapsed()
                    .as_micros()
                    .saturating_sub(validation_started.elapsed().as_micros()),
                validation_started.elapsed().as_micros()
            );
        }
        self.state = CaptureState::Landed;
        self.write_stderr_log();
        let land_us = started.elapsed().as_micros().min(u64::MAX as u128) as u64;
        Ok(LandReceipt {
            operation_id: self.meta.operation_id.clone(),
            manifest: validation.manifest,
            manifest_depth: validation.depth,
            version: validation.version,
            parent: validation.parent,
            fs_root: validation.fs_root,
            tail_hash: validation.tail_hash,
            page_count: validation.page_count,
            closure_records: validation.closure_records,
            forced,
            root_interval: self.meta.root_interval.clone(),
            child_exit: exit,
            capture_us: self.capture_us,
            land_us,
        })
    }

    /// Safe pre-land abort: only legal before land is requested. Sends an
    /// explicit `abort` line without closing stdin (so a legacy binary that
    /// treats EOF as land can never land on abort), waits up to the abort
    /// timeout, then SIGKILLs the process group while stdin is still open and
    /// reaps it. Never mutates the store; fails closed if a child dies
    /// unexpectedly, exits nonzero (outside a known forced-kill cleanup), its
    /// output drain errors/overflows, or any unexpected stdout (including a
    /// `landed` line) appears.
    pub fn abort_before_land(
        &mut self,
        timeout_ms: Option<u64>,
    ) -> Result<AbortOutcome, CaptureError> {
        match self.state {
            CaptureState::Landed => {
                return Err(state_error(
                    "capture is already landed; pre-land abort is unavailable",
                ))
            }
            CaptureState::Discarded => {
                return Ok(AbortOutcome {
                    operation_id: self.meta.operation_id.clone(),
                    manifest: self.meta.manifest,
                    already_exited: true,
                    already_discarded: true,
                    forced_kill: false,
                    exit: None,
                    store_mutated: false,
                })
            }
            CaptureState::Uncertain | CaptureState::Failed => {
                return Err(state_error(format!(
                    "capture state {:?} is not Captured; pre-land abort is unavailable",
                    self.state
                )))
            }
            CaptureState::Captured => {}
        }
        if self.land_requested {
            return Err(state_error(
                "land was already requested; pre-land abort is unavailable",
            ));
        }
        let timeout = Duration::from_millis(timeout_ms.unwrap_or(self.timeouts.abort_ms).max(1));
        let deadline = Instant::now() + timeout;

        // Dead-before-abort: the child exited without an abort request. This
        // is a lost capture, never a clean discard.
        if let Some(exit) = self
            .supervisor
            .reap(self.handle)
            .map_err(CaptureError::from)?
        {
            let drain_deadline = Instant::now() + Duration::from_millis(OUTPUT_DRAIN_GRACE_MS);
            let drain_result = self.drain_to_eof(drain_deadline, "abort");
            self.stdin.take();
            let drain_detail = match &drain_result {
                Ok(()) => "output drained to EOF".to_string(),
                Err(error) => format!("output drain failed: {error}"),
            };
            self.state = CaptureState::Failed;
            self.write_stderr_log();
            return Err(CaptureError::ChildLost {
                phase: "abort-before-request".into(),
                detail: format!(
                    "capture child exited with status {} before abort was requested ({drain_detail})",
                    exit.status_code()
                ),
                stderr_tail: self.stderr_tail.lossy_string(),
            });
        }

        let send_result = match self.stdin.as_mut() {
            Some(stdin) => send_child_line(stdin, "abort\n", timeout, "abort-send"),
            None => Err(state_error("capture child stdin is not available")),
        };
        if let Err(error) = send_result {
            // The abort trigger was not delivered; fail closed and clean up.
            let reaped = self
                .supervisor
                .reap(self.handle)
                .map_err(CaptureError::from)?;
            let exit = match reaped {
                Some(found) => Some(found),
                None => self.force_cleanup_child()?,
            };
            let drain_deadline = Instant::now() + Duration::from_millis(OUTPUT_DRAIN_GRACE_MS);
            let drain_result = self.drain_to_eof(drain_deadline, "abort");
            self.stdin.take();
            self.state = CaptureState::Uncertain;
            self.write_stderr_log();
            return Err(CaptureError::PostFetchUncertain {
                phase: "abort-send".into(),
                detail: format!(
                    "could not deliver abort trigger: {error}; child exit {exit:?}; drain {}",
                    match &drain_result {
                        Ok(()) => "reached EOF".to_string(),
                        Err(drain_error) => format!("failed: {drain_error}"),
                    }
                ),
            });
        }

        let mut forced_kill = false;
        let exit = loop {
            if let Err(error) = self.drain_available(Some(deadline)) {
                let _ = self.force_cleanup_child();
                self.stdin.take();
                self.state = CaptureState::Uncertain;
                self.write_stderr_log();
                return Err(CaptureError::PostFetchUncertain {
                    phase: "abort".into(),
                    detail: format!("capture output drain failed during pre-land abort: {error}"),
                });
            }
            if let Some(found) = self
                .supervisor
                .reap(self.handle)
                .map_err(CaptureError::from)?
            {
                break found;
            }
            let Some(remaining) = remaining_until(deadline) else {
                forced_kill = true;
                break match self.force_cleanup_child()? {
                    Some(found) => found,
                    None => {
                        self.state = CaptureState::Uncertain;
                        self.write_stderr_log();
                        return Err(CaptureError::PostFetchUncertain {
                            phase: "abort".into(),
                            detail: "forced pre-land abort cleanup did not report a child exit"
                                .into(),
                        });
                    }
                };
            };
            let slice = remaining.min(Duration::from_millis(self.timeouts.poll_interval_ms.max(1)));
            std::thread::sleep(slice);
        };
        // Close stdin only after the child is dead/reaped so an EOF-lands
        // child cannot land while still running.
        self.stdin.take();
        let drain_deadline = Instant::now() + Duration::from_millis(OUTPUT_DRAIN_GRACE_MS);
        if let Err(error) = self.drain_to_eof(drain_deadline, "abort") {
            self.state = CaptureState::Uncertain;
            self.write_stderr_log();
            return Err(CaptureError::PostFetchUncertain {
                phase: "abort".into(),
                detail: format!("pre-land abort output drain failed: {error}"),
            });
        }
        if !self.stdout_pending.is_empty() || self.stdout_contains_landed() {
            self.state = CaptureState::Uncertain;
            self.write_stderr_log();
            return Err(CaptureError::PostFetchUncertain {
                phase: "abort".into(),
                detail: format!(
                    "capture child emitted unexpected stdout during pre-land abort: {:?}",
                    String::from_utf8_lossy(&self.stdout_pending)
                ),
            });
        }
        if !forced_kill && !exit.success() {
            self.state = CaptureState::Failed;
            self.write_stderr_log();
            return Err(CaptureError::ChildLost {
                phase: "abort".into(),
                detail: format!(
                    "capture child exited with status {} during pre-land abort: {}",
                    exit.status_code(),
                    self.stderr_tail.lossy_string()
                ),
                stderr_tail: self.stderr_tail.lossy_string(),
            });
        }
        self.state = CaptureState::Discarded;
        self.write_stderr_log();
        Ok(AbortOutcome {
            operation_id: self.meta.operation_id.clone(),
            manifest: self.meta.manifest,
            already_exited: false,
            already_discarded: false,
            forced_kill,
            exit: Some(exit),
            store_mutated: false,
        })
    }

    fn discard_safely(&mut self) -> Option<String> {
        match self.abort_before_land(Some(self.timeouts.abort_ms.clamp(1, 1_000))) {
            Ok(_) => None,
            Err(error) => {
                let _ = self.force_cleanup_child();
                if self.state == CaptureState::Captured {
                    self.state = CaptureState::Failed;
                }
                Some(error.to_string())
            }
        }
    }
}

impl Drop for DeferredLiveCapture {
    fn drop(&mut self) {
        if matches!(self.state, CaptureState::Captured) && !self.land_requested {
            if let Some(stdin) = self.stdin.as_mut() {
                let quick = Duration::from_millis(self.timeouts.abort_ms.clamp(1, 250));
                let _ = send_child_line(stdin, "abort\n", quick, "drop-abort");
            }
            let deadline =
                Instant::now() + Duration::from_millis(self.timeouts.abort_ms.clamp(1, 500));
            let mut exit: Option<ExitInfo> = None;
            let mut forced_kill = false;
            let mut drain_failed = false;
            loop {
                if self.drain_available(Some(deadline)).is_err() {
                    drain_failed = true;
                }
                if drain_failed {
                    let _ = self.force_cleanup_child();
                    forced_kill = true;
                    break;
                }
                match self.supervisor.reap(self.handle) {
                    Ok(Some(found)) => {
                        exit = Some(found);
                        break;
                    }
                    Ok(None) => {
                        if remaining_until(deadline).is_none() {
                            forced_kill = true;
                            exit = self.force_cleanup_child().ok().flatten();
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => {
                        drain_failed = true;
                        let _ = self.force_cleanup_child();
                        break;
                    }
                }
            }
            self.stdin.take();
            if self.state == CaptureState::Captured {
                if drain_failed || !self.stdout_pending.is_empty() || self.stdout_contains_landed()
                {
                    self.state = CaptureState::Uncertain;
                } else if forced_kill || exit.is_some_and(|exit| exit.success()) {
                    self.state = CaptureState::Discarded;
                } else {
                    self.state = CaptureState::Failed;
                }
            }
        } else if !matches!(self.state, CaptureState::Landed | CaptureState::Discarded) {
            let _ = self.force_cleanup_child();
        } else {
            self.stdin.take();
        }
    }
}

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: Option<PathBuf>) -> Self {
        Self { path }
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            remove_file_if_exists(path);
        }
    }
}

fn spawn_deferred_live(
    start: &LiveCaptureStart,
    broker: &mut BrokeredGuestMem,
) -> Result<DeferredLiveCapture, CaptureError> {
    let _dirty_guard = TempFileGuard::new(start.dirty_bitmap_cleanup.clone());
    if !start.work_dir.is_dir() {
        return Err(invalid(format!(
            "capture work_dir {} is not a directory",
            start.work_dir.display()
        )));
    }
    require_executable_file(&start.memsnap_binary, "memsnap binary")?;
    if broker.mem_size() != start.mem_size {
        return Err(invalid(format!(
            "brokered memfd size {} != requested {}",
            broker.mem_size(),
            start.mem_size
        )));
    }
    broker.rewind_maps()?;
    let args = build_live_split_args(&LiveSplitArgsRequest {
        role: start.role,
        identity: start.fc_identity,
        mem_size: start.mem_size,
        vmstate: start.vmstate.clone(),
        store: start.store.clone(),
        parent_stores: start.parent_stores.clone(),
        fs_root: start.fs_root,
        parent_manifest: start.parent_manifest,
        dirty_bitmap: start.dirty_bitmap.clone(),
        incremental: true,
        defer_land: true,
        hash_threads: start.hash_threads,
        maps_fd: Some(MAPS_CHILD_FD),
    })?;
    let mut spec = child_spec_base(&start.memsnap_binary, &start.work_dir)
        .args(args)
        .stdin(StdioSpec::Pipe)
        .stdout(StdioSpec::Pipe)
        .stderr(StdioSpec::Pipe)
        .inherit_fd(broker.memfd_fd(), MEMFD_CHILD_FD)
        .inherit_fd(broker.maps_fd(), MAPS_CHILD_FD)
        .env(
            "AGENTVFS_MEM_SPARSE",
            if start.sparse_env { "1" } else { "0" },
        );
    spec.env_clear = false;
    let mut supervisor = ProcessSupervisor::new();
    let (handle, stdin, mut stdout, mut stderr) =
        spawn_and_take_pipes(&mut supervisor, &spec, start.timeouts.kill_grace_ms)?;
    let mut pending = Vec::new();
    let mut total = 0usize;
    let mut tail = BoundedTail::new(MAX_CAPTURE_STDERR_BYTES);
    let timeout = Duration::from_millis(start.timeouts.capture_ms.max(1));
    let captured = wait_for_protocol_hash_line(
        &mut supervisor,
        handle,
        &mut stdout,
        &mut stderr,
        &mut pending,
        &mut total,
        &mut tail,
        "captured",
        timeout,
        "capture",
        start.timeouts,
    );
    let manifest = match captured {
        Ok(hash) => hash,
        Err(failure) => {
            kill_and_reap(&mut supervisor, handle, start.timeouts.kill_grace_ms);
            if let Some(log) = &start.stderr_log {
                write_bounded_log(log, &tail);
            }
            return Err(match failure {
                WaitFailure::Exited { exit, stderr_tail } => CaptureError::ChildExited {
                    phase: "capture".into(),
                    child: handle.identity.pid,
                    status: exit.status_code(),
                    stderr_tail,
                },
                WaitFailure::Timeout { detail } => CaptureError::Timeout {
                    phase: "capture".into(),
                    timeout_ms: start.timeouts.capture_ms,
                    detail,
                },
                WaitFailure::Protocol {
                    detail,
                    stderr_tail,
                } => CaptureError::Protocol {
                    phase: "capture".into(),
                    detail,
                    stderr_tail,
                },
                WaitFailure::Overflow {
                    stream,
                    limit,
                    detail,
                } => CaptureError::OutputOverflow {
                    stream,
                    limit,
                    detail,
                },
                WaitFailure::Process(error) => CaptureError::Process { error },
                WaitFailure::Io { detail } => CaptureError::Protocol {
                    phase: "capture".into(),
                    detail,
                    stderr_tail: tail.lossy_string(),
                },
            });
        }
    };
    let capture_finished_ns = monotonic_now_ns();
    let capture_us = start
        .capture_started
        .elapsed()
        .as_micros()
        .min(u64::MAX as u128) as u64;
    let drain_deadline = Instant::now() + Duration::from_millis(OUTPUT_DRAIN_GRACE_MS.min(100));
    let _ = drain_stderr_available(&mut stderr, &mut tail, Some(drain_deadline));
    if let Some(exit) = supervisor.reap(handle).map_err(CaptureError::from)? {
        let _ = drain_stdout_available(
            &mut stdout,
            &mut pending,
            &mut total,
            MAX_CAPTURE_STDOUT_BYTES,
            "capture stdout",
            Some(drain_deadline),
        );
        kill_and_reap(&mut supervisor, handle, start.timeouts.kill_grace_ms);
        if let Some(log) = &start.stderr_log {
            write_bounded_log(log, &tail);
        }
        return Err(CaptureError::ChildLost {
            phase: "captured".into(),
            detail: format!(
                "capture child exited with status {} immediately after captured line",
                exit.status_code()
            ),
            stderr_tail: tail.lossy_string(),
        });
    }
    if let Some(log) = &start.stderr_log {
        write_bounded_log(log, &tail);
    }
    let meta = CapturedArtifactMeta {
        operation_id: start.operation_id.clone(),
        fc_identity: start.fc_identity,
        child_identity: handle.identity,
        manifest,
        manifest_depth: start.expected_depth,
        shape: start.shape.clone(),
        fs_root: start.fs_root,
        tail_hash: start.tail_hash,
        mem_size: start.mem_size,
        store: start.store.clone(),
        parent_stores: start.parent_stores.clone(),
        vmstate: start.vmstate.clone(),
        capture_started_ns: start.capture_started_ns,
        capture_finished_ns,
        root_interval: start.root_interval.clone(),
    };
    Ok(DeferredLiveCapture {
        supervisor,
        handle,
        stdin: Some(stdin),
        stdout,
        stderr,
        stdout_pending: pending,
        stdout_total: total,
        stderr_tail: tail,
        meta,
        state: CaptureState::Captured,
        land_requested: false,
        vm_resumed_at_ns: None,
        timeouts: start.timeouts,
        stderr_log: start.stderr_log.clone(),
        capture_us,
    })
}

// ---------------------------------------------------------------------------
// Parentless root live capture (pre/post per-VM swap proof interval)
// ---------------------------------------------------------------------------

/// Rejection of a root capture by the strict pre/post swap-clean interval.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootCaptureRejection {
    pub phase: RootProofPhase,
    pub failure: SwapProofFailure,
    pub verdict: RootGuardVerdict,
    pub detail: Option<String>,
}

impl RootCaptureRejection {
    fn new(
        phase: RootProofPhase,
        failure: SwapProofFailure,
        dirty_fetch_issued: bool,
        detail: Option<String>,
    ) -> Self {
        let verdict = rejected_verdict(failure.clone(), dirty_fetch_issued);
        Self {
            phase,
            failure,
            verdict,
            detail,
        }
    }

    pub fn from_failure(
        failure: SwapProofFailure,
        dirty_fetch_issued: bool,
        detail: Option<String>,
    ) -> Self {
        let phase = failure_phase(&failure);
        Self::new(phase, failure, dirty_fetch_issued, detail)
    }

    pub fn to_runtime_error(&self) -> RuntimeError {
        RuntimeError::SwapProofUnavailable {
            phase: self.phase,
            failure: self.failure.clone(),
        }
    }

    pub fn resume_fence(&self) -> ResumeFence {
        match &self.verdict {
            RootGuardVerdict::Rejected { resume_fence, .. } => *resume_fence,
            RootGuardVerdict::Verified { .. } => ResumeFence::NotNeeded,
        }
    }

    pub fn resume_allowed(&self) -> bool {
        match &self.verdict {
            RootGuardVerdict::Rejected { resume_allowed, .. } => *resume_allowed,
            RootGuardVerdict::Verified { .. } => true,
        }
    }
}

/// Root capture outcome error: proof-interval rejection (capture discarded,
/// root retry required) or a technical capture failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RootCaptureError {
    Rejected(RootCaptureRejection),
    Capture(CaptureError),
}

impl RootCaptureError {
    pub fn to_runtime_error(&self) -> RuntimeError {
        match self {
            RootCaptureError::Rejected(rejection) => rejection.to_runtime_error(),
            RootCaptureError::Capture(error) => error.to_runtime_error(),
        }
    }
}

impl From<CaptureError> for RootCaptureError {
    fn from(error: CaptureError) -> Self {
        RootCaptureError::Capture(error)
    }
}

impl std::fmt::Display for RootCaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RootCaptureError::Rejected(rejection) => write!(
                f,
                "root capture rejected ({:?}): {} (resume_fence {:?}){}",
                rejection.phase,
                rejection.failure,
                rejection.resume_fence(),
                rejection
                    .detail
                    .as_ref()
                    .map(|detail| format!(": {detail}"))
                    .unwrap_or_default()
            ),
            RootCaptureError::Capture(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for RootCaptureError {}

/// Request for one fresh parentless live root capture. The parentless shape
/// is enforced by construction: there is no parent-manifest or dirty-bitmap
/// field, and the child is launched with `--live --incremental --defer-land`,
/// no parent, no dirty bitmap and the dense depth-0 v3 shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootCaptureRequest {
    pub operation_id: OperationId,
    pub identity: FcProcessIdentity,
    pub pause_seq: u64,
    pub paused_at_ns: u64,
    pub mem_size: u64,
    pub fs_root: Hash,
    pub vmstate: PathBuf,
    pub store: PathBuf,
    pub memsnap_binary: PathBuf,
    pub work_dir: PathBuf,
    pub dirty_mode: DirtyMode,
    pub timeouts: CaptureTimeouts,
    pub hash_threads: Option<u32>,
    pub stderr_log: Option<PathBuf>,
}

fn validate_root_request(request: &RootCaptureRequest) -> Result<Hash, CaptureError> {
    if !request.identity.is_valid() {
        return Err(invalid("root capture requires a valid FC identity"));
    }
    if request.pause_seq == 0 {
        return Err(invalid("root capture requires a non-zero pause_seq"));
    }
    if request.mem_size == 0 || !request.mem_size.is_multiple_of(PAGE_SIZE) {
        return Err(invalid(format!(
            "root capture mem_size {} is not a non-zero multiple of {PAGE_SIZE}",
            request.mem_size
        )));
    }
    if request.fs_root.is_zero() {
        return Err(invalid(
            "root capture fs_root must be the non-zero tree root",
        ));
    }
    if !request.work_dir.is_dir() {
        return Err(invalid(format!(
            "root capture work_dir {} is not a directory",
            request.work_dir.display()
        )));
    }
    require_executable_file(&request.memsnap_binary, "memsnap binary")?;
    let (_len, tail_hash) = inspect_vmstate_file(&request.vmstate)?;
    Ok(tail_hash)
}

/// Outcome of a verified fresh root capture: the deferred child is still
/// held in `Captured` state, the pre/post per-VM guest_mem swap proofs
/// bracket the capture window inside one paused FC pid/start-time/pause
/// epoch, and the root is parentless/dense depth 0.
///
/// The caller must settle the dirty baseline while still paused (when
/// `dirty=union`), obtain a resume gate, resume the VM, call
/// [`VerifiedRootCapture::mark_resumed`], then land and publish. Dropping
/// without landing safely aborts the child; `land` itself validates the
/// manifest depth/fs_root/tail/closure.
pub struct VerifiedRootCapture {
    capture: DeferredLiveCapture,
    interval: RootProofInterval,
    pause: PauseContext,
    dirty_mode: DirtyMode,
    baseline: DirtyBaselineState,
    resume_gate: Option<ResumeGate>,
    resumed_at_ns: Option<u64>,
    resume_gate_used: Option<ResumeGate>,
    capture_us: u64,
}

/// State of the root's KVM∪LOG_SHMFD dirty-baseline settle (one-shot
/// fetch-and-clear while paused after the post-proof).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DirtyBaselineState {
    NotFetched,
    Settled,
    NotIssuedFailure { detail: String },
    Uncertain { detail: String },
}

/// Resume authorization returned by a root capture gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResumeGate {
    pub retained_capture_only: bool,
    pub blocked_subsequent_boundaries: bool,
}

/// Perform one fresh parentless live root capture end to end:
/// observe pre-capture per-VM guest_mem smaps Swap proof, broker the paused
/// FC guest_mem memfd, run `memsnap split --firecracker --live --incremental
/// --defer-land` with no parent/dirty bitmap (mincore present superset,
/// dense depth 0), immediately observe the post-capture proof while still
/// paused in the same pid/start-time/pause epoch, and return only if both
/// proofs bracket the capture window. Any missing/stale/identity-changing/
/// nonzero-swap proof or post-proof observation failure discards the
/// deferred child before land/publish and returns the structured rejection.
#[allow(clippy::result_large_err)]
pub fn capture_root_live(
    request: &RootCaptureRequest,
) -> Result<VerifiedRootCapture, RootCaptureError> {
    let tail_hash = validate_root_request(request).map_err(RootCaptureError::Capture)?;
    let pause = PauseContext {
        identity: request.identity,
        pause_seq: request.pause_seq,
        paused_at_ns: request.paused_at_ns,
        resumed_at_ns: None,
    };
    let mut tracker = RootProofTracker::new(pause).map_err(|failure| {
        RootCaptureError::Rejected(RootCaptureRejection::from_failure(failure, false, None))
    })?;
    let pre_now = monotonic_now_ns();
    let pre = match observe_guest_smaps_swap_proof(
        RootProofPhase::PreCapture,
        &request.identity,
        request.mem_size,
        request.pause_seq,
        pre_now,
    ) {
        Ok(proof) => proof,
        Err(CaptureError::SwapProofUnavailable { phase, failure }) => {
            return Err(RootCaptureError::Rejected(RootCaptureRejection::new(
                phase,
                failure,
                false,
                Some("pre-capture guest_mem swap-clean proof unavailable".into()),
            )))
        }
        Err(other) => return Err(RootCaptureError::Capture(other)),
    };
    if let Err(failure) = tracker.record_pre_proof(pre) {
        return Err(RootCaptureError::Rejected(
            RootCaptureRejection::from_failure(
                failure,
                false,
                Some("pre-capture proof rejected".into()),
            ),
        ));
    }
    let mut broker = BrokeredGuestMem::broker(&request.identity, request.mem_size)
        .map_err(RootCaptureError::Capture)?;
    let capture_started_ns = monotonic_now_ns();
    let started = Instant::now();
    let start = LiveCaptureStart {
        role: CaptureRole::Root,
        operation_id: request.operation_id.clone(),
        fc_identity: request.identity,
        mem_size: request.mem_size,
        fs_root: request.fs_root,
        vmstate: request.vmstate.clone(),
        store: request.store.clone(),
        memsnap_binary: request.memsnap_binary.clone(),
        work_dir: request.work_dir.clone(),
        parent_manifest: None,
        parent_stores: Vec::new(),
        dirty_bitmap: None,
        dirty_bitmap_cleanup: None,
        shape: ManifestShape::RootDense,
        expected_depth: 0,
        tail_hash,
        root_interval: None,
        capture_started_ns,
        capture_started: started,
        timeouts: request.timeouts,
        hash_threads: request.hash_threads,
        sparse_env: false,
        stderr_log: request.stderr_log.clone(),
    };
    let mut capture =
        spawn_deferred_live(&start, &mut broker).map_err(RootCaptureError::Capture)?;
    let window = CaptureWindow {
        started_ns: capture.meta.capture_started_ns,
        finished_ns: capture.meta.capture_finished_ns,
    };
    let post_now = monotonic_now_ns();
    let post = match observe_guest_smaps_swap_proof(
        RootProofPhase::PostCapture,
        &request.identity,
        request.mem_size,
        request.pause_seq,
        post_now,
    ) {
        Ok(proof) => proof,
        Err(error) => {
            let failure = match error {
                CaptureError::SwapProofUnavailable { failure, .. } => failure,
                other => SwapProofFailure::MalformedEvidence {
                    source: SwapProofSource::GuestSmaps,
                    reason: other.to_string(),
                },
            };
            let discard_detail = capture.discard_safely();
            let detail = match discard_detail {
                Some(discard) => format!(
                    "post-capture guest_mem swap-clean proof unavailable; capture discarded ({discard})"
                ),
                None => {
                    "post-capture guest_mem swap-clean proof unavailable; capture discarded before land/publish"
                        .into()
                }
            };
            return Err(RootCaptureError::Rejected(RootCaptureRejection::new(
                RootProofPhase::PostCapture,
                failure,
                false,
                Some(detail),
            )));
        }
    };
    if let Err(failure) = tracker.record_post_proof(post) {
        let discard_detail = capture.discard_safely();
        let detail = Some(match discard_detail {
            Some(discard) => format!("post-capture proof rejected; capture discarded ({discard})"),
            None => "post-capture proof rejected; capture discarded before land/publish".into(),
        });
        return Err(RootCaptureError::Rejected(RootCaptureRejection::new(
            RootProofPhase::PostCapture,
            failure,
            false,
            detail,
        )));
    }
    if let Err(failure) = tracker.record_capture_window(window) {
        let _ = capture.discard_safely();
        return Err(RootCaptureError::Rejected(
            RootCaptureRejection::from_failure(
                failure,
                false,
                Some("capture window rejected; capture discarded".into()),
            ),
        ));
    }
    match tracker.evaluate() {
        RootGuardVerdict::Verified { interval, .. } => {
            if !interval.brackets_capture()
                || !interval.permits_absent_zero_at(window.started_ns)
                || !interval.permits_absent_zero_at(window.finished_ns)
            {
                let failure = SwapProofFailure::InvalidProof {
                    reason: "capture window is not inside the verified proof interval; absent-slot zeroing unsafe"
                        .into(),
                };
                let _ = capture.discard_safely();
                return Err(RootCaptureError::Rejected(RootCaptureRejection::new(
                    RootProofPhase::PostCapture,
                    failure,
                    false,
                    Some(
                        "root proof interval does not bracket the capture; capture discarded"
                            .into(),
                    ),
                )));
            }
            capture.set_root_interval(interval.clone());
            let capture_us = capture.capture_us();
            Ok(VerifiedRootCapture {
                capture,
                interval,
                pause,
                dirty_mode: request.dirty_mode,
                baseline: DirtyBaselineState::NotFetched,
                resume_gate: None,
                resumed_at_ns: None,
                resume_gate_used: None,
                capture_us,
            })
        }
        RootGuardVerdict::Rejected { failure, .. } => {
            let _ = capture.discard_safely();
            Err(RootCaptureError::Rejected(
                RootCaptureRejection::from_failure(
                    failure,
                    false,
                    Some(
                        "root guard rejected the capture; capture discarded before land/publish"
                            .into(),
                    ),
                ),
            ))
        }
    }
}

impl VerifiedRootCapture {
    pub fn artifact_ref(&self) -> CapturedArtifactRef {
        self.capture.artifact_ref()
    }

    pub fn meta(&self) -> &CapturedArtifactMeta {
        self.capture.meta()
    }

    pub fn manifest(&self) -> Hash {
        self.capture.meta().manifest
    }

    pub fn interval(&self) -> &RootProofInterval {
        &self.interval
    }

    pub fn fc_identity(&self) -> FcProcessIdentity {
        self.pause.identity
    }

    pub fn child_identity(&self) -> FcProcessIdentity {
        self.capture.child_identity()
    }

    pub fn capture_state(&self) -> CaptureState {
        self.capture.state()
    }

    pub fn dirty_baseline_state(&self) -> &DirtyBaselineState {
        &self.baseline
    }

    pub fn resume_gate_used(&self) -> Option<ResumeGate> {
        self.resume_gate_used
    }

    pub fn is_resumed(&self) -> bool {
        self.resumed_at_ns.is_some()
    }

    pub fn capture_us(&self) -> u64 {
        self.capture_us
    }

    pub fn stderr_tail(&self) -> String {
        self.capture.stderr_tail()
    }

    /// Fetch-and-clear the KVM∪LOG_SHMFD dirty union once while still
    /// paused, settling the root's dirty baseline for later Diffs. The root
    /// capture itself never used a dirty bitmap. Fetch-and-clear is one-shot:
    /// a second call fails and a failed/uncertain response poisons the
    /// normal resume gate (only the explicit retained-capture gate may
    /// proceed, with subsequent boundaries blocked).
    pub fn settle_dirty_baseline(
        &mut self,
        fc_api_socket: &Path,
        timeout_ms: Option<u64>,
    ) -> Result<DirtyUnionLog, CaptureError> {
        if self.dirty_mode != DirtyMode::Union {
            return Err(invalid(
                "dirty baseline settle requires dirty=union policy; mincore is an explicit opt-in",
            ));
        }
        if self.resumed_at_ns.is_some() || self.resume_gate.is_some() {
            return Err(state_error(
                "dirty baseline must be settled while paused before acquiring the resume gate",
            ));
        }
        match &self.baseline {
            DirtyBaselineState::Settled => {
                return Err(state_error(
                    "dirty baseline already settled; fetch-and-clear is one-shot",
                ))
            }
            DirtyBaselineState::Uncertain { detail } => {
                return Err(CaptureError::PostFetchUncertain {
                    phase: "dirty-fetch".into(),
                    detail: format!("dirty baseline fetch already uncertain: {detail}"),
                })
            }
            DirtyBaselineState::NotFetched | DirtyBaselineState::NotIssuedFailure { .. } => {}
        }
        let timeout = timeout_ms
            .unwrap_or(self.capture.timeouts.dirty_fetch_ms)
            .max(1);
        match fetch_guest_dirty_log(fc_api_socket, self.capture.meta.mem_size, timeout) {
            Ok(log) => {
                self.baseline = DirtyBaselineState::Settled;
                Ok(log)
            }
            Err(CaptureError::DirtyFetch { detail, uncertain }) => {
                if uncertain {
                    self.baseline = DirtyBaselineState::Uncertain {
                        detail: detail.clone(),
                    };
                    Err(CaptureError::PostFetchUncertain {
                        phase: "dirty-fetch".into(),
                        detail: format!("root dirty baseline fetch-and-clear uncertain: {detail}"),
                    })
                } else {
                    self.baseline = DirtyBaselineState::NotIssuedFailure {
                        detail: detail.clone(),
                    };
                    Err(CaptureError::DirtyFetch {
                        detail,
                        uncertain: false,
                    })
                }
            }
            Err(other) => {
                let detail = other.to_string();
                self.baseline = DirtyBaselineState::Uncertain {
                    detail: detail.clone(),
                };
                Err(CaptureError::PostFetchUncertain {
                    phase: "dirty-fetch".into(),
                    detail,
                })
            }
        }
    }

    /// Acquire the normal pause-exit gate. For `dirty=union` the dirty
    /// baseline must be settled first; a failed/uncertain fetch requires the
    /// explicit retained-capture gate or stop/restore/new root.
    pub fn resume_gate(&mut self) -> Result<ResumeGate, CaptureError> {
        if self.resumed_at_ns.is_some() || self.resume_gate.is_some() {
            return Err(state_error(
                "resume gate already issued or VM already marked resumed",
            ));
        }
        let gate = match self.dirty_mode {
            DirtyMode::Mincore => ResumeGate {
                retained_capture_only: false,
                blocked_subsequent_boundaries: false,
            },
            DirtyMode::Union => match &self.baseline {
                DirtyBaselineState::Settled => ResumeGate {
                    retained_capture_only: false,
                    blocked_subsequent_boundaries: false,
                },
                DirtyBaselineState::NotFetched => {
                    return Err(state_error(
                        "root dirty baseline not settled before resume (settle_dirty_baseline while still paused)",
                    ))
                }
                DirtyBaselineState::NotIssuedFailure { detail } => {
                    return Err(CaptureError::DirtyFetch {
                        detail: detail.clone(),
                        uncertain: false,
                    })
                }
                DirtyBaselineState::Uncertain { detail } => {
                    return Err(CaptureError::PostFetchUncertain {
                        phase: "dirty-fetch".into(),
                        detail: format!("resume blocked: dirty baseline fetch uncertain: {detail}"),
                    })
                }
            },
        };
        self.resume_gate = Some(gate);
        Ok(gate)
    }

    /// Explicit retained-capture resume gate after a dirty-fetch failure:
    /// the caller may resume only by retaining this same capture and blocking
    /// subsequent checkpoint boundaries until this capture lands/publishes or
    /// the generation is stopped/restored.
    pub fn resume_gate_retained_capture_after_dirty_failure(
        &mut self,
    ) -> Result<ResumeGate, CaptureError> {
        if self.resumed_at_ns.is_some() || self.resume_gate.is_some() {
            return Err(state_error(
                "resume gate already issued or VM already marked resumed",
            ));
        }
        match &self.baseline {
            DirtyBaselineState::Uncertain { .. } => {
                let gate = ResumeGate {
                    retained_capture_only: true,
                    blocked_subsequent_boundaries: true,
                };
                self.resume_gate = Some(gate);
                Ok(gate)
            }
            other => Err(state_error(format!(
                "retained-capture resume requires an uncertain dirty baseline fetch, got {other:?}"
            ))),
        }
    }

    /// Record the post-proof resume instant after the caller actually resumed
    /// the paused FC. Requires a resume gate acquired beforehand.
    pub fn mark_resumed(&mut self, resumed_at_ns: u64) -> Result<(), CaptureError> {
        if self.resumed_at_ns.is_some() {
            return Err(state_error("VM resume was already marked"));
        }
        if self.pause.resumed_at_ns.is_some() {
            return Err(state_error("pause context already resumed"));
        }
        if resumed_at_ns < self.pause.paused_at_ns {
            return Err(invalid(format!(
                "resumed_at_ns {resumed_at_ns} precedes paused_at_ns {}",
                self.pause.paused_at_ns
            )));
        }
        if self.resume_gate.is_none() {
            return Err(state_error(
                "resume_gate must be acquired before mark_resumed",
            ));
        }
        self.capture.mark_vm_resumed(resumed_at_ns)?;
        let gate = self.resume_gate.take().expect("resume gate checked above");
        self.pause.resumed_at_ns = Some(resumed_at_ns);
        self.resumed_at_ns = Some(resumed_at_ns);
        self.resume_gate_used = Some(gate);
        Ok(())
    }

    /// Land the verified root artifact after resume. Validates the manifest
    /// depth 0 / dense FC v3 shape / fs_root / tail / closure and includes
    /// the verified proof interval in the receipt.
    pub fn land(
        &mut self,
        expected: &CapturedArtifactRef,
        timeout_ms: Option<u64>,
    ) -> Result<LandReceipt, CaptureError> {
        if self.resumed_at_ns.is_none() {
            return Err(state_error(
                "post-proof resume must be marked before root land",
            ));
        }
        let mut receipt = self.capture.land(expected, timeout_ms)?;
        receipt.root_interval = Some(self.interval.clone());
        Ok(receipt)
    }

    pub(crate) fn land_for_publication(
        &mut self,
        expected: &CapturedArtifactRef,
        timeout_ms: Option<u64>,
    ) -> Result<LandReceipt, CaptureError> {
        if self.resumed_at_ns.is_none() {
            return Err(state_error(
                "post-proof resume must be marked before root land",
            ));
        }
        let mut receipt = self.capture.land_for_publication(expected, timeout_ms)?;
        receipt.root_interval = Some(self.interval.clone());
        Ok(receipt)
    }

    /// Explicit boundary force-land for the verified root artifact; same
    /// ordering and validation as [`VerifiedRootCapture::land`].
    pub fn force_land(
        &mut self,
        expected: &CapturedArtifactRef,
        timeout_ms: Option<u64>,
    ) -> Result<LandReceipt, CaptureError> {
        if self.resumed_at_ns.is_none() {
            return Err(state_error(
                "post-proof resume must be marked before root force-land",
            ));
        }
        let mut receipt = self.capture.force_land(expected, timeout_ms)?;
        receipt.root_interval = Some(self.interval.clone());
        Ok(receipt)
    }

    /// Safe pre-land abort of the root artifact (never mutates the store).
    pub fn abort_before_land(
        &mut self,
        timeout_ms: Option<u64>,
    ) -> Result<AbortOutcome, CaptureError> {
        self.capture.abort_before_land(timeout_ms)
    }
}

// ---------------------------------------------------------------------------
// Parented Diff live capture
// ---------------------------------------------------------------------------

/// Shape of a parented live Diff's manifest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffManifestShape {
    /// Sparse Firecracker v4 linked to the parent at parent_depth + 1.
    Sparse,
    /// Dense flatten v3 (depth 0, no parent linkage).
    DenseFlatten,
}

/// Request for one parented live Diff capture (deferred child; dirty union
/// and prefault are invoked via the helpers before this call by the caller).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffCaptureRequest {
    pub operation_id: OperationId,
    pub identity: FcProcessIdentity,
    pub pause_seq: u64,
    pub mem_size: u64,
    pub fs_root: Hash,
    pub vmstate: PathBuf,
    pub store: PathBuf,
    /// Nearest-first read-only parent memory layers (nested fork chain).
    pub parent_stores: Vec<PathBuf>,
    pub memsnap_binary: PathBuf,
    pub work_dir: PathBuf,
    pub parent_manifest: Hash,
    pub shape: DiffManifestShape,
    pub dirty_mode: DirtyMode,
    pub dirty_log: Option<DirtyUnionLog>,
    pub timeouts: CaptureTimeouts,
    pub hash_threads: Option<u32>,
    pub stderr_log: Option<PathBuf>,
}

/// Spawn the deferred live Diff child against `parent_manifest` and return
/// its owned `Captured` artifact (the child blocks for explicit land/abort).
/// `dirty=union` requires the already-fetched KVM∪LOG_SHMFD dirty union;
/// `dirty=mincore` is the explicit opt-in and rejects a dirty bitmap.
fn capture_diff_live_inner(
    request: &DiffCaptureRequest,
    broker: &mut BrokeredGuestMem,
) -> Result<DeferredLiveCapture, CaptureError> {
    if !request.identity.is_valid() {
        return Err(invalid("diff capture requires a valid FC identity"));
    }
    if request.pause_seq == 0 {
        return Err(invalid("diff capture requires a non-zero pause_seq"));
    }
    if request.mem_size == 0 || !request.mem_size.is_multiple_of(PAGE_SIZE) {
        return Err(invalid(format!(
            "diff capture mem_size {} is not a non-zero multiple of {PAGE_SIZE}",
            request.mem_size
        )));
    }
    if request.fs_root.is_zero() {
        return Err(invalid(
            "diff capture fs_root must be the non-zero tree root",
        ));
    }
    if request.parent_manifest.is_zero() {
        return Err(invalid("diff capture requires a non-zero parent manifest"));
    }
    if !request.work_dir.is_dir() {
        return Err(invalid(format!(
            "diff capture work_dir {} is not a directory",
            request.work_dir.display()
        )));
    }
    require_executable_file(&request.memsnap_binary, "memsnap binary")?;
    let (_len, tail_hash) = inspect_vmstate_file(&request.vmstate)?;
    let dirty_body = match request.dirty_mode {
        DirtyMode::Union => {
            let log = request.dirty_log.as_ref().ok_or_else(|| {
                invalid(
                    "parented diff with dirty=union requires the fetched guest-dirty-log (KVM∪LOG_SHMFD) before capture",
                )
            })?;
            let validated = DirtyUnionLog::parse(&log.body, Some(request.mem_size))
                .map_err(|error| invalid(format!("dirty log body rejected: {error}")))?;
            Some(validated.body)
        }
        DirtyMode::Mincore => {
            if request.dirty_log.is_some() {
                return Err(invalid(
                    "dirty=mincore must not carry a dirty bitmap; reject the fetched dirty log",
                ));
            }
            None
        }
    };
    let (shape, expected_depth) = parent_depth_for_shape(
        &request.store,
        &request.parent_stores,
        &request.parent_manifest,
        request.mem_size,
        request.shape,
    )?;
    let mut dirty_path: Option<PathBuf> = None;
    if let Some(body) = &dirty_body {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = request.work_dir.join(format!(
            "dirty-{}-{}-{counter}.json",
            request.operation_id.as_str(),
            std::process::id()
        ));
        let write = (|| -> Result<(), CaptureError> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .map_err(|error| CaptureError::Io {
                    path: path.display().to_string(),
                    action: "create dirty log".into(),
                    reason: error.to_string(),
                })?;
            file.write_all(body).map_err(|error| CaptureError::Io {
                path: path.display().to_string(),
                action: "write dirty log".into(),
                reason: error.to_string(),
            })?;
            file.flush().map_err(|error| CaptureError::Io {
                path: path.display().to_string(),
                action: "flush dirty log".into(),
                reason: error.to_string(),
            })?;
            Ok(())
        })();
        if let Err(error) = write {
            remove_file_if_exists(&path);
            return Err(error);
        }
        dirty_path = Some(path);
    }
    let sparse_env = matches!(shape, ManifestShape::DiffSparse { .. });
    let start = LiveCaptureStart {
        role: CaptureRole::Diff,
        operation_id: request.operation_id.clone(),
        fc_identity: request.identity,
        mem_size: request.mem_size,
        fs_root: request.fs_root,
        vmstate: request.vmstate.clone(),
        store: request.store.clone(),
        memsnap_binary: request.memsnap_binary.clone(),
        work_dir: request.work_dir.clone(),
        parent_manifest: Some(request.parent_manifest),
        parent_stores: request.parent_stores.clone(),
        dirty_bitmap: dirty_path.clone(),
        dirty_bitmap_cleanup: dirty_path,
        shape,
        expected_depth,
        tail_hash,
        root_interval: None,
        capture_started_ns: monotonic_now_ns(),
        capture_started: Instant::now(),
        timeouts: request.timeouts,
        hash_threads: request.hash_threads,
        sparse_env,
        stderr_log: request.stderr_log.clone(),
    };
    spawn_deferred_live(&start, broker)
}

pub fn capture_diff_live(
    request: &DiffCaptureRequest,
) -> Result<DeferredLiveCapture, CaptureError> {
    let mut broker = BrokeredGuestMem::broker(&request.identity, request.mem_size)?;
    capture_diff_live_inner(request, &mut broker)
}

pub fn capture_diff_live_cow(
    request: &DiffCaptureRequest,
    cow: &crate::cow::CowChildExport,
) -> Result<DeferredLiveCapture, CaptureError> {
    let upper = cow.upper().try_clone().map_err(|error| CaptureError::Io {
        path: "COW upper".into(),
        action: "clone upper fd".into(),
        reason: error.to_string(),
    })?;
    let mut broker = BrokeredGuestMem::from_cow_upper(
        &request.identity,
        request.mem_size,
        upper,
        &request.work_dir,
    )?;
    capture_diff_live_inner(request, &mut broker)
}
