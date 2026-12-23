//! Phase 1 process ownership foundation for the Rust Sandbox Runtime.
//!
//! This module is the generic, synchronous ownership layer underneath the
//! Phase 1 Firecracker `fs_only` lifecycle. It deliberately contains no
//! Runtime control socket server and no Firecracker driver: only process
//! specification/supervision, identity and reaping, runtime leases, the
//! rebuildable process-state cache, short Unix socket path helpers, and
//! stale/PID-reuse recovery classification.
//!
//! # Process identity and the single reaper
//!
//! A supervised process is identified by `(pid, start_time_ticks)` (the
//! Phase 0 [`FcProcessIdentity`]) plus a `pidfd` opened immediately after
//! spawn. The pidfd is the signal handle: signals never target a numeric pid
//! that could have been reused. Before any process-group signal the
//! supervisor re-reads `/proc/<pid>/stat` and verifies the recorded start
//! time, so a mismatched (reused) PID is reported, never signalled.
//!
//! [`ProcessSupervisor`] owns every spawned [`std::process::Child`]. All
//! exit observation goes through one pull-driven reaper path
//! ([`ProcessSupervisor::reap_exited`] / `reap` / `wait_exit`), so each child
//! is reaped exactly once and exit information is idempotent. Adopted orphans
//! use the same pidfd path, but their external parent reaps them; when
//! `waitid` returns `ECHILD`, exit is observed by polling the pidfd and the
//! exit status remains unknown. No thread is spawned per sandbox (or at all):
//! supervision is driven synchronously by the caller and waits on the pidfd
//! with `poll(2)`. `Drop` is a best-effort safety net that SIGKILLs and reaps
//! anything the caller left behind.
//!
//! # Lease, state, and recovery
//!
//! [`RuntimeLease`] is a non-blocking `flock(LOCK_EX|LOCK_NB)` on a lease
//! file (default `runtime.lease`): a second live writer is refused
//! immediately with [`ProcessError::WriterLeaseHeld`], while a crashed
//! writer's lock is released by the kernel when its fd closes. The runtime
//! lease coordinates the Runtime/state single-writer role; it is separate
//! from a store's `writer.lock`, which nydusd/AgentVfs continue to hold.
//!
//! [`ProcessStateRecord`] written through [`ProcessStateStore`] is a minimal
//! **rebuildable cache** for one sandbox: sandbox/generation handles, one or
//! more process entries (role/key, identity, status, socket, extensible
//! `extra`), a sandbox socket hint and an extensible `cache` payload. Writes
//! are atomic (tmp file → fsync → rename → directory fsync). It is never
//! committed truth (CAS stays the only truth); corrupt, stale, zombie,
//! exited and PID-reused records are classified by [`recover_process`] /
//! [`recover_process_with_socket`] rather than trusted, and a reused PID
//! (same pid, different start time) is reported without ever being
//! signalled.
//!
//! # Short socket paths
//!
//! Unix `sun_path` is bounded by [`MAX_UNIX_SOCKET_PATH_BYTES`]. The helpers
//! here validate Phase 0 socket paths, deterministically hash an oversized
//! leaf name under the configured short `socket_dir`, create a private
//! socket directory, and classify a path as absent/live/stale/non-socket so
//! only a provably stale socket is ever removed.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::sandbox_runtime::{
    FcProcessIdentity, KillEscalation, RuntimeError, MAX_UNIX_SOCKET_PATH_BYTES,
};

/// Process-state cache format version.
pub const PROCESS_STATE_FORMAT_VERSION: u32 = 1;
/// Default file name for the rebuildable process-state cache.
pub const PROCESS_STATE_FILE: &str = "process-state.json";
/// Process key used for a storage seed's reserved family serve.
pub const SEED_SERVE_PROCESS_KEY: &str = "seed_serve";
/// Default file name for the non-blocking runtime writer lease.
pub const RUNTIME_LEASE_FILE: &str = "runtime.lease";
/// Upper bound on a process-state record read from disk.
pub const MAX_PROCESS_STATE_BYTES: u64 = 1 << 20;
/// Upper bound on lease metadata read from disk.
pub const MAX_LEASE_METADATA_BYTES: u64 = 4096;

const DEFAULT_READY_POLL_MS: u64 = 10;
const DEFAULT_KILL_REAP_WAIT_MS: u64 = 5_000;
const MIN_HASH_HEX_PREFIX: usize = 8;
const MAX_HASH_HEX_PREFIX: usize = 16;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// Structured errors
// ---------------------------------------------------------------------------

/// Structured process-ownership error. Every failure has a stable `kind`
/// tag; variants map onto Phase 0 [`RuntimeError`] shapes where one exists.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProcessError {
    InvalidSpec {
        reason: String,
    },
    SpawnFailed {
        program: String,
        reason: String,
    },
    IdentityUnavailable {
        pid: u32,
        reason: String,
    },
    PidfdFailed {
        pid: u32,
        errno: i32,
        reason: String,
    },
    PidfdGetfdFailed {
        pid: u32,
        target_fd: RawFd,
        errno: i32,
        reason: String,
    },
    ProcUnavailable {
        pid: u32,
        reason: String,
    },
    UnknownProcess {
        key: u64,
    },
    IdentityMismatch {
        expected: FcProcessIdentity,
        actual: FcProcessIdentity,
    },
    PidReused {
        recorded: FcProcessIdentity,
        observed_start_time_ticks: u64,
    },
    ChildExited {
        child: u32,
        status: i32,
    },
    ReadyTimeout {
        phase: String,
        timeout_ms: u64,
    },
    StopTimeout {
        child: u32,
        timeout_ms: u64,
    },
    WaitFailed {
        child: u32,
        reason: String,
    },
    ReapFailed {
        child: u32,
        reason: String,
    },
    SignalFailed {
        child: u32,
        signal: i32,
        reason: String,
    },
    InvalidStateRecord {
        reason: String,
    },
    StateIo {
        path: String,
        reason: String,
    },
    StateCorrupt {
        path: String,
        reason: String,
    },
    StateUnsupportedVersion {
        path: String,
        version: u32,
    },
    WriterLeaseHeld {
        path: String,
        holder: Option<LeaseHolder>,
    },
    LeaseIo {
        path: String,
        reason: String,
    },
    SocketPathInvalid {
        path: String,
        reason: String,
    },
    SocketPathTooLong {
        path: String,
        bytes: usize,
        max_bytes: usize,
    },
    SocketIo {
        path: String,
        reason: String,
    },
    SocketLive {
        path: String,
    },
    SocketNotSocket {
        path: String,
    },
}

impl ProcessError {
    /// Map onto the Phase 0 Runtime error vocabulary where a faithful
    /// variant exists; other ownership errors become `InvalidRequest` with
    /// the structured display text.
    pub fn to_runtime_error(&self) -> RuntimeError {
        match self {
            ProcessError::ChildExited { child, status } => RuntimeError::ChildExited {
                child: u64::from(*child),
                status: *status,
            },
            ProcessError::ReadyTimeout { phase, timeout_ms } => RuntimeError::Timeout {
                phase: phase.clone(),
                timeout_ms: *timeout_ms,
            },
            ProcessError::StopTimeout { timeout_ms, .. } => RuntimeError::Timeout {
                phase: "stop".into(),
                timeout_ms: *timeout_ms,
            },
            ProcessError::WriterLeaseHeld { .. } => RuntimeError::WriterLeaseHeld {
                detail: self.to_string(),
            },
            _ => RuntimeError::InvalidRequest {
                reason: self.to_string(),
            },
        }
    }
}

impl fmt::Display for ProcessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProcessError::InvalidSpec { reason } => write!(f, "invalid process spec: {reason}"),
            ProcessError::SpawnFailed { program, reason } => {
                write!(f, "spawn {program} failed: {reason}")
            }
            ProcessError::IdentityUnavailable { pid, reason } => {
                write!(f, "identity unavailable for pid {pid}: {reason}")
            }
            ProcessError::PidfdFailed { pid, errno, reason } => {
                write!(f, "pidfd_open({pid}) failed (errno {errno}): {reason}")
            }
            ProcessError::PidfdGetfdFailed {
                pid,
                target_fd,
                errno,
                reason,
            } => write!(
                f,
                "pidfd_getfd(pid {pid}, fd {target_fd}) failed (errno {errno}): {reason}"
            ),
            ProcessError::ProcUnavailable { pid, reason } => {
                write!(f, "cannot read /proc/{pid}/stat: {reason}")
            }
            ProcessError::UnknownProcess { key } => {
                write!(f, "unknown supervised process key {key}")
            }
            ProcessError::IdentityMismatch { expected, actual } => write!(
                f,
                "process identity mismatch: expected pid {} start {}, observed pid {} start {}",
                expected.pid, expected.start_time_ticks, actual.pid, actual.start_time_ticks
            ),
            ProcessError::PidReused {
                recorded,
                observed_start_time_ticks,
            } => write!(
                f,
                "pid {} was reused: recorded start {} observed start {}",
                recorded.pid, recorded.start_time_ticks, observed_start_time_ticks
            ),
            ProcessError::ChildExited { child, status } => {
                write!(f, "child {child} exited with status {status}")
            }
            ProcessError::ReadyTimeout { phase, timeout_ms } => {
                write!(
                    f,
                    "process not ready in phase '{phase}' within {timeout_ms}ms"
                )
            }
            ProcessError::StopTimeout { child, timeout_ms } => {
                write!(f, "child {child} did not exit within {timeout_ms}ms")
            }
            ProcessError::WaitFailed { child, reason } => {
                write!(f, "wait for child {child} failed: {reason}")
            }
            ProcessError::ReapFailed { child, reason } => {
                write!(f, "reap of child {child} failed: {reason}")
            }
            ProcessError::SignalFailed {
                child,
                signal,
                reason,
            } => write!(f, "signal {signal} to child {child} failed: {reason}"),
            ProcessError::InvalidStateRecord { reason } => {
                write!(f, "invalid process state record: {reason}")
            }
            ProcessError::StateIo { path, reason } => {
                write!(f, "process state I/O at {path}: {reason}")
            }
            ProcessError::StateCorrupt { path, reason } => {
                write!(f, "corrupt process state at {path}: {reason}")
            }
            ProcessError::StateUnsupportedVersion { path, version } => {
                write!(f, "unsupported process state format {version} at {path}")
            }
            ProcessError::WriterLeaseHeld { path, holder } => match holder {
                Some(holder) => write!(
                    f,
                    "runtime lease {path} is held by '{}' (pid {}, start {})",
                    holder.holder, holder.pid, holder.start_time_ticks
                ),
                None => write!(f, "runtime lease {path} is already held"),
            },
            ProcessError::LeaseIo { path, reason } => {
                write!(f, "runtime lease I/O at {path}: {reason}")
            }
            ProcessError::SocketPathInvalid { path, reason } => {
                write!(f, "invalid socket path {path}: {reason}")
            }
            ProcessError::SocketPathTooLong {
                path,
                bytes,
                max_bytes,
            } => write!(
                f,
                "socket path {path} is {bytes} bytes, over the {max_bytes}-byte SUN_LEN bound"
            ),
            ProcessError::SocketIo { path, reason } => {
                write!(f, "socket I/O at {path}: {reason}")
            }
            ProcessError::SocketLive { path } => {
                write!(f, "socket {path} is live; refusing to remove it")
            }
            ProcessError::SocketNotSocket { path } => {
                write!(f, "path {path} is not a Unix socket; refusing to remove it")
            }
        }
    }
}

impl std::error::Error for ProcessError {}

impl From<ProcessError> for RuntimeError {
    fn from(error: ProcessError) -> Self {
        error.to_runtime_error()
    }
}

// ---------------------------------------------------------------------------
// Process identity (/proc start time + pidfd)
// ---------------------------------------------------------------------------

/// Process identity is the Phase 0 `(pid, start_time_ticks)` pair.
pub type ProcessIdentity = FcProcessIdentity;

/// Observer outcome for a recorded identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProcessObservation {
    Running {
        identity: ProcessIdentity,
    },
    Zombie {
        identity: ProcessIdentity,
    },
    Gone,
    PidReused {
        recorded: ProcessIdentity,
        observed_start_time_ticks: u64,
    },
}

struct ProcStat {
    state: char,
    pgrp: u32,
    start_time_ticks: u64,
}

fn parse_proc_stat(bytes: &[u8]) -> Result<ProcStat, String> {
    let close = bytes
        .iter()
        .rposition(|&byte| byte == b')')
        .ok_or_else(|| "missing comm terminator".to_string())?;
    let rest = std::str::from_utf8(&bytes[close + 1..])
        .map_err(|error| format!("non-UTF-8 trailing stat fields: {error}"))?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // Trailing fields start at field 3 (state); pgrp is field 5 and
    // starttime is field 22.
    if fields.len() < 20 {
        return Err(format!(
            "expected at least 20 trailing stat fields, got {}",
            fields.len()
        ));
    }
    let state = fields[0]
        .chars()
        .next()
        .ok_or_else(|| "missing process state".to_string())?;
    let pgrp = fields[2]
        .parse::<u32>()
        .map_err(|error| format!("invalid pgrp {:?}: {error}", fields[2]))?;
    let start_token = fields[19];
    let start_time_ticks = start_token
        .parse::<u64>()
        .map_err(|error| format!("invalid starttime {start_token:?}: {error}"))?;
    Ok(ProcStat {
        state,
        pgrp,
        start_time_ticks,
    })
}

fn read_proc_stat(pid: u32) -> Result<Option<ProcStat>, ProcessError> {
    if pid == 0 {
        return Err(ProcessError::ProcUnavailable {
            pid,
            reason: "pid 0 has no /proc entry".into(),
        });
    }
    let path = format!("/proc/{pid}/stat");
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(ProcessError::ProcUnavailable {
                pid,
                reason: error.to_string(),
            })
        }
    };
    parse_proc_stat(&bytes)
        .map(Some)
        .map_err(|reason| ProcessError::ProcUnavailable { pid, reason })
}

/// Read the start-time tick of a live (or zombie) process from `/proc`.
pub fn proc_start_time_ticks(pid: u32) -> Result<Option<u64>, ProcessError> {
    Ok(read_proc_stat(pid)?.map(|stat| stat.start_time_ticks))
}

/// Build the Phase 0-compatible identity of an existing process.
pub fn process_identity(pid: u32) -> Result<ProcessIdentity, ProcessError> {
    let stat = read_proc_stat(pid)?.ok_or_else(|| ProcessError::ProcUnavailable {
        pid,
        reason: "process does not exist".into(),
    })?;
    if stat.start_time_ticks == 0 {
        return Err(ProcessError::IdentityUnavailable {
            pid,
            reason: "start_time_ticks is zero".into(),
        });
    }
    Ok(ProcessIdentity {
        pid,
        start_time_ticks: stat.start_time_ticks,
    })
}

fn validate_identity(identity: &ProcessIdentity) -> Result<(), ProcessError> {
    if !identity.is_valid() {
        return Err(ProcessError::IdentityUnavailable {
            pid: identity.pid,
            reason: "identity requires non-zero pid and start_time_ticks".into(),
        });
    }
    Ok(())
}

/// Observe a recorded identity against `/proc`: running, zombie, gone, or
/// PID reused (same pid, different start time). A reused PID is never
/// considered the recorded process.
pub fn observe_process(identity: &ProcessIdentity) -> Result<ProcessObservation, ProcessError> {
    validate_identity(identity)?;
    let Some(stat) = read_proc_stat(identity.pid)? else {
        return Ok(ProcessObservation::Gone);
    };
    if stat.start_time_ticks != identity.start_time_ticks {
        return Ok(ProcessObservation::PidReused {
            recorded: *identity,
            observed_start_time_ticks: stat.start_time_ticks,
        });
    }
    match stat.state {
        'Z' | 'X' | 'x' => Ok(ProcessObservation::Zombie {
            identity: *identity,
        }),
        _ => Ok(ProcessObservation::Running {
            identity: *identity,
        }),
    }
}

/// Non-reaping exit check for an owned child (`waitid(WNOWAIT|WNOHANG)`):
/// keeps the leader as an unreaped zombie so its pid (and process-group id)
/// stays pinned while descendants are cleaned up.
fn leader_exited_raw(pidfd_raw: i32, pid: u32) -> Result<bool, ProcessError> {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        let rc = unsafe {
            libc::waitid(
                libc::P_PIDFD,
                pidfd_raw as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if rc == 0 {
            let seen_pid = unsafe { info.si_pid() };
            return Ok(seen_pid != 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if error.raw_os_error() == Some(libc::ECHILD) {
            return poll_pidfd_exited(pidfd_raw, pid);
        }
        return Err(ProcessError::WaitFailed {
            child: pid,
            reason: format!("waitid(pidfd): {error}"),
        });
    }
}

fn poll_pidfd_exited(pidfd_raw: i32, pid: u32) -> Result<bool, ProcessError> {
    let mut pfd = libc::pollfd {
        fd: pidfd_raw,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let rc = unsafe { libc::poll(&mut pfd as *mut libc::pollfd, 1, 0) };
        if rc > 0 {
            return Ok(pfd.revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) != 0);
        }
        if rc == 0 {
            return Ok(false);
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(ProcessError::WaitFailed {
            child: pid,
            reason: format!("poll adopted pidfd: {error}"),
        });
    }
}

/// True while any process belongs to `pgid`; `EPERM` means it exists.
fn process_group_exists(pgid: u32) -> Result<bool, ProcessError> {
    let rc = unsafe { libc::kill(-(pgid as libc::pid_t), 0) };
    if rc == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ESRCH) => Ok(false),
        Some(libc::EPERM) => Ok(true),
        _ => Err(ProcessError::WaitFailed {
            child: pgid,
            reason: format!("kill(-{pgid}, 0): {error}"),
        }),
    }
}

/// Count live/zombie members of `pgid` other than `exclude_pid`. Used while
/// the leader is still an unreaped zombie so the pgid cannot be reused.
fn process_group_other_members(pgid: u32, exclude_pid: u32) -> Result<usize, ProcessError> {
    let entries = fs::read_dir("/proc").map_err(|error| ProcessError::ProcUnavailable {
        pid: pgid,
        reason: format!("read /proc: {error}"),
    })?;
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
        if let Ok(Some(stat)) = read_proc_stat(pid) {
            if stat.pgrp == pgid && stat.state != 'X' && stat.state != 'x' {
                count += 1;
            }
        }
    }
    Ok(count)
}

fn open_pidfd(pid: u32) -> Result<OwnedFd, ProcessError> {
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0u32) };
    if fd < 0 {
        let error = io::Error::last_os_error();
        return Err(ProcessError::PidfdFailed {
            pid,
            errno: error.raw_os_error().unwrap_or(0),
            reason: error.to_string(),
        });
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

/// Open a pidfd for a recorded (pid, start_time_ticks) identity after
/// verifying the identity is observed as running, then re-verify after the
/// pidfd is open. A zombie, gone process, or reused PID is refused; the
/// returned pidfd pins the exact process for later pidfd operations such as
/// [`pidfd_getfd`].
pub fn open_verified_pidfd(identity: &ProcessIdentity) -> Result<OwnedFd, ProcessError> {
    validate_identity(identity)?;
    match observe_process(identity)? {
        ProcessObservation::Running { .. } => {}
        ProcessObservation::Zombie { .. } => {
            return Err(ProcessError::ProcUnavailable {
                pid: identity.pid,
                reason: "process is a zombie, not running".into(),
            })
        }
        ProcessObservation::Gone => {
            return Err(ProcessError::ProcUnavailable {
                pid: identity.pid,
                reason: "process is gone".into(),
            })
        }
        ProcessObservation::PidReused {
            observed_start_time_ticks,
            ..
        } => {
            return Err(ProcessError::PidReused {
                recorded: *identity,
                observed_start_time_ticks,
            })
        }
    }
    let pidfd = open_pidfd(identity.pid)?;
    match process_identity(identity.pid) {
        Ok(observed) if observed == *identity => Ok(pidfd),
        Ok(observed) => Err(ProcessError::IdentityMismatch {
            expected: *identity,
            actual: observed,
        }),
        Err(error) => Err(error),
    }
}

/// Duplicate `target_fd` from the process pinned by `pidfd` via
/// `pidfd_getfd(2)`. The returned error carries the target pid and errno for
/// diagnostics; a closed/negative target is rejected before the syscall.
pub fn pidfd_getfd(
    pidfd: RawFd,
    target_fd: RawFd,
    owner_pid: u32,
) -> Result<OwnedFd, ProcessError> {
    if pidfd < 0 || target_fd < 0 {
        return Err(ProcessError::PidfdGetfdFailed {
            pid: owner_pid,
            target_fd,
            errno: libc::EINVAL,
            reason: "pidfd and target fd must be non-negative".into(),
        });
    }
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_getfd, pidfd, target_fd, 0u32) };
    if fd < 0 {
        let error = io::Error::last_os_error();
        return Err(ProcessError::PidfdGetfdFailed {
            pid: owner_pid,
            target_fd,
            errno: error.raw_os_error().unwrap_or(0),
            reason: error.to_string(),
        });
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

fn pidfd_send_signal_fd(pidfd_raw: i32, signal: i32) -> io::Result<()> {
    let rc = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd_raw,
            signal as libc::c_int,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn signal_process_group(pgid: u32, signal: i32) -> io::Result<()> {
    let rc = unsafe { libc::kill(-(pgid as libc::pid_t), signal) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

// ---------------------------------------------------------------------------
// Process specification and supervisor
// ---------------------------------------------------------------------------

/// How a supervised process stdio stream is wired. `File` is direction
/// aware: for stdin it opens the path read-only (so a FIFO or regular file
/// can feed guest control), while for stdout/stderr it creates/truncates a
/// `0600` log file. `Append` is output-only.
///
/// `Fd(RawFd)` duplicates a caller-owned file descriptor with
/// `F_DUPFD_CLOEXEC` at spawn time and hands the duplicate to the child.
/// The caller's original fd stays open and usable (for example the write side
/// of a serial FIFO opened `O_RDWR` and passed as both guest stdin and the
/// Runtime's control channel); the caller must keep the fd alive until
/// [`ProcessSupervisor::spawn`] returns.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum StdioSpec {
    #[default]
    Null,
    Inherit,
    /// Read-only file/FIFO for stdin; truncate/create `0600` file for outputs.
    File(PathBuf),
    /// Append/create `0600` file at this path (stdout/stderr only).
    Append(PathBuf),
    /// Caller-owned fd: duplicated into the child at spawn, caller retains it.
    Fd(RawFd),
    /// Anonymous pipe, taken by the caller after spawn with
    /// [`ProcessSupervisor::take_stdin`] / `take_stdout` / `take_stderr`.
    Pipe,
}

impl StdioSpec {
    /// Borrow a caller-owned file descriptor (see [`StdioSpec::Fd`]).
    pub fn fd(raw_fd: RawFd) -> Self {
        StdioSpec::Fd(raw_fd)
    }

    /// Borrow a caller-owned file's descriptor (kept open by the caller
    /// until spawn).
    pub fn from_file(file: &File) -> Self {
        StdioSpec::Fd(file.as_raw_fd())
    }

    fn open_input(&self) -> io::Result<Stdio> {
        match self {
            StdioSpec::Null => Ok(Stdio::null()),
            StdioSpec::Inherit => Ok(Stdio::inherit()),
            StdioSpec::File(path) => {
                let file = OpenOptions::new().read(true).open(path)?;
                Ok(Stdio::from(file))
            }
            StdioSpec::Append(_) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Append is not valid for stdin",
            )),
            StdioSpec::Fd(raw_fd) => Ok(Stdio::from(dup_raw_fd(*raw_fd)?)),
            StdioSpec::Pipe => Ok(Stdio::piped()),
        }
    }

    fn open_output(&self) -> io::Result<Stdio> {
        match self {
            StdioSpec::Null => Ok(Stdio::null()),
            StdioSpec::Inherit => Ok(Stdio::inherit()),
            StdioSpec::File(path) => {
                let file = OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(path)?;
                Ok(Stdio::from(file))
            }
            StdioSpec::Append(path) => {
                let file = OpenOptions::new()
                    .append(true)
                    .create(true)
                    .mode(0o600)
                    .open(path)?;
                Ok(Stdio::from(file))
            }
            StdioSpec::Fd(raw_fd) => Ok(Stdio::from(dup_raw_fd(*raw_fd)?)),
            StdioSpec::Pipe => Ok(Stdio::piped()),
        }
    }
}

fn dup_raw_fd(raw_fd: RawFd) -> io::Result<File> {
    if raw_fd < 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot duplicate a negative fd",
        ));
    }
    let dup = unsafe { libc::fcntl(raw_fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(dup) })
}

fn apply_inherited_fds(inherited: &[InheritedFd]) -> io::Result<()> {
    for fd in inherited {
        if fd.source == fd.target {
            let flags = unsafe { libc::fcntl(fd.target, libc::F_GETFD) };
            if flags < 0 {
                return Err(io::Error::last_os_error());
            }
            if unsafe { libc::fcntl(fd.target, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
                return Err(io::Error::last_os_error());
            }
        } else if unsafe { libc::dup2(fd.source, fd.target) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    for fd in inherited {
        if fd.source != fd.target && !inherited.iter().any(|other| other.target == fd.source) {
            unsafe {
                libc::close(fd.source);
            }
        }
    }
    Ok(())
}

/// One source fd made available to a spawned child at a fixed target fd
/// number. Before spawning, the supervisor duplicates each caller-owned
/// `source` into a private `FD_CLOEXEC` descriptor above every target number,
/// so `source` may equal `target`, equal another pair's target, or repeat
/// across pairs without `dup2` ever clobbering a live source. The child then
/// `dup2`s each normalized source onto its `target` in `pre_exec` (clearing
/// `FD_CLOEXEC` on the target) and closes the normalized copies before exec.
/// The caller can therefore refer to the deterministic `target` number in the
/// child's arguments (for example `--memfd-fd 10`). The caller must keep
/// `source` open until [`ProcessSupervisor::spawn`] returns; the caller's
/// descriptors are never modified or closed, and the private duplicates are
/// closed once spawn returns (on success or failure). Free target numbers are
/// transiently held open by private `FD_CLOEXEC` copies during spawn so
/// `Command`'s internal pipe descriptors cannot allocate onto a target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InheritedFd {
    pub source: RawFd,
    pub target: RawFd,
}

/// Declarative specification of one supervised process, built on
/// `std::process::Command`. Spawned processes default to their own process
/// group (`process_group(0)`) so group signals reach descendants without
/// touching unrelated processes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessSpec {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub env_clear: bool,
    pub env: Vec<(OsString, OsString)>,
    pub env_removes: Vec<OsString>,
    pub current_dir: Option<PathBuf>,
    pub stdin: StdioSpec,
    pub stdout: StdioSpec,
    pub stderr: StdioSpec,
    pub inherited_fds: Vec<InheritedFd>,
    pub own_process_group: bool,
}

impl ProcessSpec {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env_clear: false,
            env: Vec::new(),
            env_removes: Vec::new(),
            current_dir: None,
            stdin: StdioSpec::Null,
            stdout: StdioSpec::Null,
            stderr: StdioSpec::Null,
            inherited_fds: Vec::new(),
            own_process_group: true,
        }
    }

    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn env_clear(mut self) -> Self {
        self.env_clear = true;
        self
    }

    /// Remove an ambient environment variable from the child's environment
    /// (applied after inheritance and before [`ProcessSpec::env`] values).
    pub fn env_remove(mut self, key: impl Into<OsString>) -> Self {
        self.env_removes.push(key.into());
        self
    }

    /// Make the caller-owned `source` fd available to the child at the fixed
    /// fd number `target` (see [`InheritedFd`]). Sources may match their own
    /// target, another pair's target, or repeat across pairs; targets must be
    /// distinct and at least fd 3. The caller must keep the source fd open
    /// until [`ProcessSupervisor::spawn`] returns.
    pub fn inherit_fd(mut self, source: RawFd, target: RawFd) -> Self {
        self.inherited_fds.push(InheritedFd { source, target });
        self
    }

    pub fn current_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.current_dir = Some(dir.into());
        self
    }

    pub fn stdin(mut self, spec: StdioSpec) -> Self {
        self.stdin = spec;
        self
    }

    pub fn stdout(mut self, spec: StdioSpec) -> Self {
        self.stdout = spec;
        self
    }

    pub fn stderr(mut self, spec: StdioSpec) -> Self {
        self.stderr = spec;
        self
    }

    pub fn own_process_group(mut self, own: bool) -> Self {
        self.own_process_group = own;
        self
    }

    pub fn validate(&self) -> Result<(), ProcessError> {
        let program = self.program.as_os_str().as_bytes();
        if program.is_empty() {
            return Err(ProcessError::InvalidSpec {
                reason: "program must not be empty".into(),
            });
        }
        if program.contains(&0) {
            return Err(ProcessError::InvalidSpec {
                reason: "program contains NUL".into(),
            });
        }
        for arg in &self.args {
            if arg.as_bytes().contains(&0) {
                return Err(ProcessError::InvalidSpec {
                    reason: "argument contains NUL".into(),
                });
            }
        }
        for (key, value) in &self.env {
            let key_bytes = key.as_bytes();
            if key_bytes.is_empty() || key_bytes.contains(&0) || key.as_bytes().contains(&b'=') {
                return Err(ProcessError::InvalidSpec {
                    reason: format!("invalid environment key {:?}", key),
                });
            }
            if value.as_bytes().contains(&0) {
                return Err(ProcessError::InvalidSpec {
                    reason: format!("environment value for {:?} contains NUL", key),
                });
            }
        }
        for key in &self.env_removes {
            let key_bytes = key.as_bytes();
            if key_bytes.is_empty() || key_bytes.contains(&0) || key_bytes.contains(&b'=') {
                return Err(ProcessError::InvalidSpec {
                    reason: format!("invalid environment remove key {:?}", key),
                });
            }
        }
        for (index, fd) in self.inherited_fds.iter().enumerate() {
            if fd.source < 3 || fd.target < 3 {
                return Err(ProcessError::InvalidSpec {
                    reason: format!(
                        "inherited fd pair {index} ({}, {}) must both be >= 3",
                        fd.source, fd.target
                    ),
                });
            }
            for (other_index, other) in self.inherited_fds.iter().enumerate() {
                if index == other_index {
                    continue;
                }
                if other.target == fd.target {
                    return Err(ProcessError::InvalidSpec {
                        reason: format!(
                            "inherited fd target {} is duplicated by pairs {index} and {other_index}",
                            fd.target
                        ),
                    });
                }
            }
        }
        if let Some(dir) = &self.current_dir {
            if dir.as_os_str().as_bytes().is_empty() {
                return Err(ProcessError::InvalidSpec {
                    reason: "current_dir must not be empty".into(),
                });
            }
        }
        Ok(())
    }

    fn normalize_inherited_fds(
        &self,
        program: &str,
    ) -> Result<(Vec<InheritedFd>, Vec<OwnedFd>), ProcessError> {
        if self.inherited_fds.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let max_target = self
            .inherited_fds
            .iter()
            .map(|fd| fd.target)
            .max()
            .unwrap_or(2);
        let min_source = max_target.saturating_add(1).max(3);
        let mut normalized = Vec::with_capacity(self.inherited_fds.len());
        let mut owned = Vec::with_capacity(self.inherited_fds.len());
        for fd in &self.inherited_fds {
            let flags = unsafe { libc::fcntl(fd.source, libc::F_GETFD) };
            if flags < 0 {
                return Err(ProcessError::SpawnFailed {
                    program: program.to_string(),
                    reason: format!(
                        "inherited fd source {} is not open: {}",
                        fd.source,
                        io::Error::last_os_error()
                    ),
                });
            }
            let dup = unsafe { libc::fcntl(fd.source, libc::F_DUPFD_CLOEXEC, min_source) };
            if dup < 0 {
                return Err(ProcessError::SpawnFailed {
                    program: program.to_string(),
                    reason: format!(
                        "failed to normalize inherited fd source {}: {}",
                        fd.source,
                        io::Error::last_os_error()
                    ),
                });
            }
            let owned_fd = unsafe { OwnedFd::from_raw_fd(dup) };
            if dup <= max_target {
                return Err(ProcessError::SpawnFailed {
                    program: program.to_string(),
                    reason: format!(
                        "no free descriptor above inherited fd target {max_target} for source {}",
                        fd.source
                    ),
                });
            }
            normalized.push(InheritedFd {
                source: owned_fd.as_raw_fd(),
                target: fd.target,
            });
            owned.push(owned_fd);
        }
        Ok((normalized, owned))
    }

    fn reserve_free_target(
        anchor: RawFd,
        target: RawFd,
        program: &str,
    ) -> Result<Option<OwnedFd>, ProcessError> {
        for _ in 0..8 {
            if unsafe { libc::fcntl(target, libc::F_GETFD) } >= 0 {
                return Ok(None);
            }
            let dup = unsafe { libc::fcntl(anchor, libc::F_DUPFD_CLOEXEC, target) };
            if dup < 0 {
                return Err(ProcessError::SpawnFailed {
                    program: program.to_string(),
                    reason: format!(
                        "failed to reserve inherited fd target {target}: {}",
                        io::Error::last_os_error()
                    ),
                });
            }
            if dup == target {
                return Ok(Some(unsafe { OwnedFd::from_raw_fd(dup) }));
            }
            unsafe {
                libc::close(dup);
            }
        }
        Err(ProcessError::SpawnFailed {
            program: program.to_string(),
            reason: format!("could not reserve inherited fd target {target}"),
        })
    }

    fn build_command(&self) -> Result<(Command, Vec<OwnedFd>), ProcessError> {
        self.validate()?;
        let program = self.program.display().to_string();
        let stdin = self
            .stdin
            .open_input()
            .map_err(|error| ProcessError::SpawnFailed {
                program: program.clone(),
                reason: format!("stdin: {error}"),
            })?;
        let map_output = |label: &str, spec: &StdioSpec| -> Result<Stdio, ProcessError> {
            spec.open_output()
                .map_err(|error| ProcessError::SpawnFailed {
                    program: program.clone(),
                    reason: format!("{label}: {error}"),
                })
        };
        let stdout = map_output("stdout", &self.stdout)?;
        let stderr = map_output("stderr", &self.stderr)?;
        let (normalized, mut guards) = self.normalize_inherited_fds(&program)?;
        if let Some(anchor) = normalized.first().map(|fd| fd.source) {
            // Command allocates its internal stdio/error pipes from free fds;
            // hold any free target number open until spawn returns so those
            // pipes cannot land on a target. The child pre_exec replaces the
            // guard copy with the normalized source via dup2.
            for fd in &self.inherited_fds {
                if let Some(guard) = Self::reserve_free_target(anchor, fd.target, &program)? {
                    guards.push(guard);
                }
            }
        }
        let mut command = Command::new(&self.program);
        command.args(&self.args);
        if self.env_clear {
            command.env_clear();
        }
        for key in &self.env_removes {
            command.env_remove(key);
        }
        for (key, value) in &self.env {
            command.env(key, value);
        }
        if let Some(dir) = &self.current_dir {
            command.current_dir(dir);
        }
        command.stdin(stdin);
        command.stdout(stdout);
        command.stderr(stderr);
        if self.own_process_group {
            command.process_group(0);
        }
        if !normalized.is_empty() {
            let inherited = normalized;
            // SAFETY: the pre_exec closure only performs async-signal-safe
            // dup2/fcntl/close syscalls on validated descriptor numbers; it
            // allocates nothing and touches no shared locks after fork. Every
            // normalized source is a distinct fd above all targets, so the
            // dup2 order cannot clobber another live source. Free targets are
            // held open by caller-side CLOEXEC guards until spawn completes so
            // Command's internal pipes/error pipe can never land on a target.
            unsafe {
                command.pre_exec(move || apply_inherited_fds(&inherited));
            }
        }
        Ok((command, guards))
    }
}

/// Exit information normalized from `std::process::ExitStatus`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitInfo {
    pub exited: bool,
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub core_dumped: bool,
}

impl ExitInfo {
    pub fn from_status(status: ExitStatus) -> Self {
        let exited = status.code().is_some();
        Self {
            exited,
            code: status.code(),
            signal: status.signal(),
            core_dumped: status.core_dumped(),
        }
    }

    pub fn success(&self) -> bool {
        self.exited && self.code == Some(0)
    }

    /// Status reported through Phase 0 `RuntimeError::ChildExited`: the exit
    /// code, or `128 + signal` for a signalled process.
    pub fn status_code(&self) -> i32 {
        self.code
            .unwrap_or_else(|| 128 + self.signal.unwrap_or_default())
    }
}

/// Handle to one process owned by a [`ProcessSupervisor`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessHandle {
    pub key: u64,
    pub identity: ProcessIdentity,
}

/// One observed exit from the single reaper.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessExit {
    pub handle: ProcessHandle,
    pub exit: ExitInfo,
}

/// Readiness deadline policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadyPolicy {
    pub phase: String,
    pub timeout_ms: u64,
    pub poll_interval_ms: u64,
}

impl ReadyPolicy {
    pub fn new(timeout_ms: u64, phase: impl Into<String>) -> Self {
        Self {
            phase: phase.into(),
            timeout_ms,
            poll_interval_ms: DEFAULT_READY_POLL_MS,
        }
    }

    pub fn with_poll_interval_ms(mut self, poll_interval_ms: u64) -> Self {
        self.poll_interval_ms = poll_interval_ms.max(1);
        self
    }
}

/// Result of a successful readiness wait.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadyInfo {
    pub waited_ms: u64,
    pub attempts: u32,
}

/// Stop policy: SIGTERM grace, then SIGKILL grace, optionally targeting the
/// whole process group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StopPolicy {
    pub term_grace_ms: u64,
    pub kill_grace_ms: u64,
    pub signal_process_group: bool,
}

impl Default for StopPolicy {
    fn default() -> Self {
        Self::from(KillEscalation::default())
    }
}

impl From<KillEscalation> for StopPolicy {
    fn from(escalation: KillEscalation) -> Self {
        Self {
            term_grace_ms: escalation.term_grace_ms,
            kill_grace_ms: escalation.kill_grace_ms,
            signal_process_group: true,
        }
    }
}

impl From<&KillEscalation> for StopPolicy {
    fn from(escalation: &KillEscalation) -> Self {
        Self::from(escalation.clone())
    }
}

impl StopPolicy {
    pub fn with_term_grace_ms(mut self, term_grace_ms: u64) -> Self {
        self.term_grace_ms = term_grace_ms;
        self
    }

    pub fn with_kill_grace_ms(mut self, kill_grace_ms: u64) -> Self {
        self.kill_grace_ms = kill_grace_ms;
        self
    }

    pub fn with_process_group(mut self, signal_process_group: bool) -> Self {
        self.signal_process_group = signal_process_group;
        self
    }
}

/// Result of stop/kill.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopOutcome {
    pub handle: ProcessHandle,
    pub already_exited: bool,
    pub term_signal_sent: bool,
    pub kill_signal_sent: bool,
    pub escalated: bool,
    pub exit: ExitInfo,
}

struct ManagedProcess {
    child: Option<Child>,
    identity: ProcessIdentity,
    pidfd: OwnedFd,
    own_process_group: bool,
    kill_on_drop: bool,
    /// Set once the leader has been reaped; the record is kept until an
    /// owned process group is confirmed ESRCH (no signal is ever sent after
    /// the leader is reaped, preserving PID-reuse protection).
    reaped_exit: Option<ExitInfo>,
}

enum ReapAdvance {
    Running,
    PendingGroup,
    Done(ExitInfo),
}

impl ManagedProcess {
    fn leader_exited(&self) -> Result<bool, ProcessError> {
        if self.reaped_exit.is_some() {
            return Ok(true);
        }
        leader_exited_raw(self.pidfd.as_raw_fd(), self.identity.pid)
    }

    fn signal_group_while_unreaped(&self, signal: i32) -> Result<bool, ProcessError> {
        if !self.own_process_group || self.reaped_exit.is_some() {
            return Ok(false);
        }
        match signal_process_group(self.identity.pid, signal) {
            Ok(()) => Ok(true),
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(false),
            Err(error) => Err(ProcessError::SignalFailed {
                child: self.identity.pid,
                signal,
                reason: format!("kill(-{}): {error}", self.identity.pid),
            }),
        }
    }

    fn reap_leader(&mut self) -> Result<ExitInfo, ProcessError> {
        if let Some(exit) = self.reaped_exit {
            return Ok(exit);
        }
        let status = if let Some(child) = &mut self.child {
            match child.try_wait() {
                Ok(Some(status)) => status,
                Ok(None) => {
                    return Err(ProcessError::WaitFailed {
                child: self.identity.pid,
                reason: "waitid reported exit but try_wait found a running child".into(),
                    })
                }
                Err(error) => {
                    return Err(ProcessError::ReapFailed {
                child: self.identity.pid,
                reason: error.to_string(),
                    })
        }
    }
        } else {
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            loop {
                let rc = unsafe {
                    libc::waitid(
                        libc::P_PIDFD,
                        self.pidfd.as_raw_fd() as libc::id_t,
                        &mut info,
                        libc::WEXITED,
                    )
                };
                if rc == 0 {
                    break;
                }
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                if error.raw_os_error() == Some(libc::ECHILD) {
                    if !poll_pidfd_exited(self.pidfd.as_raw_fd(), self.identity.pid)? {
                        return Err(ProcessError::WaitFailed {
                            child: self.identity.pid,
                            reason: "adopted process is still running".into(),
                        });
                    }
                    let exit = ExitInfo {
                        exited: false,
                        code: None,
                        signal: None,
                        core_dumped: false,
                    };
                    self.reaped_exit = Some(exit);
                    return Ok(exit);
                }
                return Err(ProcessError::ReapFailed {
                    child: self.identity.pid,
                    reason: error.to_string(),
                });
            }
            unsafe { ExitStatus::from_raw(info.si_status()) }
        };
        let exit = ExitInfo::from_status(status);
        self.reaped_exit = Some(exit);
        Ok(exit)
    }

    /// One non-blocking progression of the single reaper. An owned process
    /// group is only considered finished after its other members are gone,
    /// the leader is reaped, and the process group is ESRCH.
    fn advance(&mut self) -> Result<ReapAdvance, ProcessError> {
        if let Some(exit) = self.reaped_exit {
            if self.own_process_group && process_group_exists(self.identity.pid)? {
                return Ok(ReapAdvance::PendingGroup);
            }
            return Ok(ReapAdvance::Done(exit));
        }
        if !leader_exited_raw(self.pidfd.as_raw_fd(), self.identity.pid)? {
            return Ok(ReapAdvance::Running);
        }
        if self.own_process_group {
            let others = process_group_other_members(self.identity.pid, self.identity.pid)?;
            if others > 0 {
                // The unreaped leader zombie pins the pid/pgid, so the group
                // signal can never hit a reused process group.
                let _ = self.signal_group_while_unreaped(libc::SIGKILL)?;
                return Ok(ReapAdvance::PendingGroup);
            }
        }
        let exit = self.reap_leader()?;
        if self.own_process_group && process_group_exists(self.identity.pid)? {
            return Ok(ReapAdvance::PendingGroup);
        }
        Ok(ReapAdvance::Done(exit))
    }

    fn leader_exited_and_group_clear(&self) -> Result<bool, ProcessError> {
        if self.reaped_exit.is_some() {
            return Ok(!self.own_process_group || !process_group_exists(self.identity.pid)?);
        }
        if !leader_exited_raw(self.pidfd.as_raw_fd(), self.identity.pid)? {
            return Ok(false);
        }
        if self.own_process_group
            && process_group_other_members(self.identity.pid, self.identity.pid)? > 0
        {
            return Ok(false);
        }
        Ok(true)
    }
}

struct CompletedProcess {
    handle: ProcessHandle,
    exit: ExitInfo,
}

/// Owns all supervised children for one Runtime instance. It spawns no
/// threads: reaping and exit waiting are synchronous, pull-driven operations
/// on the caller's thread. All exit observation flows through this single
/// reaper, so each child is reaped exactly once and status queries are
/// idempotent. Owned process groups are only forgotten after their
/// descendants are cleaned up and the group is ESRCH.
pub struct ProcessSupervisor {
    next_key: u64,
    live: BTreeMap<u64, ManagedProcess>,
    completed: BTreeMap<u64, CompletedProcess>,
}

impl Default for ProcessSupervisor {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessSupervisor {
    pub fn new() -> Self {
        Self {
            next_key: 0,
            live: BTreeMap::new(),
            completed: BTreeMap::new(),
        }
    }

    /// Spawn one process under supervision: `Command::spawn`, then open its
    /// pidfd and record its `/proc` start time. A failure after spawn kills
    /// and reaps the child before returning the structured error.
    pub fn spawn(&mut self, spec: &ProcessSpec) -> Result<ProcessHandle, ProcessError> {
        let program = spec.program.display().to_string();
        let (mut command, inherited_guards) = spec.build_command()?;
        let spawned = command.spawn();
        drop(inherited_guards);
        let mut child = spawned.map_err(|error| ProcessError::SpawnFailed {
            program: program.clone(),
            reason: error.to_string(),
        })?;
        let pid = child.id();
        let pidfd = match open_pidfd(pid) {
            Ok(pidfd) => pidfd,
            Err(error) => {
                cleanup_failed_spawn(&mut child, None, spec.own_process_group);
                return Err(error);
            }
        };
        let identity = match process_identity(pid) {
            Ok(identity) => identity,
            Err(error) => {
                cleanup_failed_spawn(&mut child, Some(&pidfd), spec.own_process_group);
                return Err(error);
            }
        };
        let key = self.next_key;
        self.next_key = self.next_key.wrapping_add(1);
        self.live.insert(
            key,
            ManagedProcess {
                child: Some(child),
                identity,
                pidfd,
                own_process_group: spec.own_process_group,
                kill_on_drop: true,
                reaped_exit: None,
            },
        );
        Ok(ProcessHandle { key, identity })
    }

    /// Take the stdin pipe of a live process spawned with
    /// [`StdioSpec::Pipe`] for stdin. Returns `None` when the stream was not
    /// piped or was already taken. A completed or unknown handle is an error.
    pub fn take_stdin(
        &mut self,
        handle: ProcessHandle,
    ) -> Result<Option<ChildStdin>, ProcessError> {
        let process = self.live_process_mut(handle)?;
        Ok(process.child.as_mut().and_then(|child| child.stdin.take()))
    }

    /// Take the stdout pipe of a live process spawned with [`StdioSpec::Pipe`].
    pub fn take_stdout(
        &mut self,
        handle: ProcessHandle,
    ) -> Result<Option<ChildStdout>, ProcessError> {
        let process = self.live_process_mut(handle)?;
        Ok(process.child.as_mut().and_then(|child| child.stdout.take()))
    }

    /// Take the stderr pipe of a live process spawned with [`StdioSpec::Pipe`].
    pub fn take_stderr(
        &mut self,
        handle: ProcessHandle,
    ) -> Result<Option<ChildStderr>, ProcessError> {
        let process = self.live_process_mut(handle)?;
        Ok(process.child.as_mut().and_then(|child| child.stderr.take()))
    }

    fn live_process_mut(
        &mut self,
        handle: ProcessHandle,
    ) -> Result<&mut ManagedProcess, ProcessError> {
        if let Some(exit) = self.completed_exit(handle)? {
            return Err(ProcessError::ChildExited {
                child: handle.identity.pid,
                status: exit.status_code(),
            });
        }
        let Some(process) = self.live.get_mut(&handle.key) else {
            return Err(ProcessError::UnknownProcess { key: handle.key });
        };
        if process.identity != handle.identity {
            return Err(ProcessError::IdentityMismatch {
                expected: handle.identity,
                actual: process.identity,
            });
        }
        Ok(process)
    }

    /// Live (not yet reaped) handles.
    pub fn live_handles(&self) -> Vec<ProcessHandle> {
        self.live
            .iter()
            .map(|(&key, process)| ProcessHandle {
                key,
                identity: process.identity,
            })
            .collect()
    }

    pub fn live_count(&self) -> usize {
        self.live.len()
    }

    pub fn is_live(&self, handle: ProcessHandle) -> bool {
        self.live
            .get(&handle.key)
            .map(|process| process.identity == handle.identity)
            .unwrap_or(false)
    }

    pub fn is_completed(&self, handle: ProcessHandle) -> bool {
        self.completed
            .get(&handle.key)
            .map(|completed| completed.handle.identity == handle.identity)
            .unwrap_or(false)
    }

    /// Completed exit status for a handle, if it has been reaped and its
    /// owned process group (when any) is ESRCH.
    pub fn exit_status(&self, handle: ProcessHandle) -> Option<ExitInfo> {
        self.completed.get(&handle.key).and_then(|completed| {
            (completed.handle.identity == handle.identity).then_some(completed.exit)
        })
    }

    /// Adopt a live process created by an earlier Runtime process. The
    /// pid/start-time must match the persisted identity before any later
    /// signal is allowed.
    pub fn adopt(&mut self, handle: ProcessHandle) -> Result<(), ProcessError> {
        if self.live.contains_key(&handle.key) || self.completed.contains_key(&handle.key) {
            return Err(ProcessError::UnknownProcess { key: handle.key });
        }
        let pidfd = open_verified_pidfd(&handle.identity)?;
        let stat = read_proc_stat(handle.identity.pid)?.ok_or_else(|| {
            ProcessError::ProcUnavailable {
                pid: handle.identity.pid,
                reason: "process exited during adoption".into(),
            }
        })?;
        if stat.start_time_ticks != handle.identity.start_time_ticks || stat.pgrp != handle.identity.pid {
            return Err(ProcessError::InvalidSpec {
                reason: "adopted process identity or process-group leadership changed".into(),
            });
        }
        self.next_key = self.next_key.max(handle.key.checked_add(1).ok_or(
            ProcessError::UnknownProcess { key: handle.key },
        )?);
        self.live.insert(
            handle.key,
            ManagedProcess {
                child: None,
                identity: handle.identity,
                pidfd,
                own_process_group: true,
                kill_on_drop: false,
                reaped_exit: None,
            },
        );
        Ok(())
    }

    pub fn activate_adopted(&mut self, handle: ProcessHandle) -> Result<(), ProcessError> {
        let process = self.live_process_mut(handle)?;
        process.kill_on_drop = true;
        Ok(())
    }

    /// The single reaper pass: non-blocking check of every live child.
    /// Returns each newly reaped exit exactly once, only after an owned
    /// process group has been cleaned up and is ESRCH.
    pub fn reap_exited(&mut self) -> Result<Vec<ProcessExit>, ProcessError> {
        let keys: Vec<u64> = self.live.keys().copied().collect();
        let mut exits = Vec::new();
        for key in keys {
            if let Some(exit) = self.try_reap_key(key)? {
                exits.push(exit);
            }
        }
        Ok(exits)
    }

    /// Non-blocking single-handle reap. Returns the exit once; subsequent
    /// calls return the same recorded exit without touching `waitpid`.
    pub fn reap(&mut self, handle: ProcessHandle) -> Result<Option<ExitInfo>, ProcessError> {
        if let Some(exit) = self.completed_exit(handle)? {
            return Ok(Some(exit));
        }
        let Some(process) = self.live.get(&handle.key) else {
            return Err(ProcessError::UnknownProcess { key: handle.key });
        };
        if process.identity != handle.identity {
            return Err(ProcessError::IdentityMismatch {
                expected: handle.identity,
                actual: process.identity,
            });
        }
        Ok(self.try_reap_key(handle.key)?.map(|exit| exit.exit))
    }

    fn try_reap_key(&mut self, key: u64) -> Result<Option<ProcessExit>, ProcessError> {
        let advance = {
            let Some(process) = self.live.get_mut(&key) else {
                return Ok(None);
            };
            process.advance()?
        };
        let ReapAdvance::Done(exit) = advance else {
            return Ok(None);
        };
        let Some(process) = self.live.get(&key) else {
            return Ok(None);
        };
        let identity = process.identity;
        let handle = ProcessHandle { key, identity };
        self.live.remove(&key);
        self.completed
            .insert(key, CompletedProcess { handle, exit });
        Ok(Some(ProcessExit { handle, exit }))
    }

    fn complete_handle(&mut self, handle: ProcessHandle, exit: ExitInfo) {
        self.live.remove(&handle.key);
        self.completed
            .insert(handle.key, CompletedProcess { handle, exit });
    }

    fn completed_exit(&self, handle: ProcessHandle) -> Result<Option<ExitInfo>, ProcessError> {
        if let Some(completed) = self.completed.get(&handle.key) {
            if completed.handle.identity != handle.identity {
                return Err(ProcessError::IdentityMismatch {
                    expected: handle.identity,
                    actual: completed.handle.identity,
                });
            }
            return Ok(Some(completed.exit));
        }
        Ok(None)
    }

    fn live_pidfd_raw(&self, handle: ProcessHandle) -> Result<i32, ProcessError> {
        if let Some(exit) = self.completed_exit(handle)? {
            return Err(ProcessError::ChildExited {
                child: handle.identity.pid,
                status: exit.status_code(),
            });
        }
        let Some(process) = self.live.get(&handle.key) else {
            return Err(ProcessError::UnknownProcess { key: handle.key });
        };
        if process.identity != handle.identity {
            return Err(ProcessError::IdentityMismatch {
                expected: handle.identity,
                actual: process.identity,
            });
        }
        Ok(process.pidfd.as_raw_fd())
    }

    fn live_leader_exited(&self, handle: ProcessHandle) -> Result<bool, ProcessError> {
        if self.completed_exit(handle)?.is_some() {
            return Ok(true);
        }
        let Some(process) = self.live.get(&handle.key) else {
            return Err(ProcessError::UnknownProcess { key: handle.key });
        };
        if process.identity != handle.identity {
            return Err(ProcessError::IdentityMismatch {
                expected: handle.identity,
                actual: process.identity,
            });
        }
        process.leader_exited()
    }

    /// If the leader has exited, finish owned-group cleanup and reap it
    /// (bounded); otherwise return `None` without reaping anything.
    fn exited_and_reaped(
        &mut self,
        handle: ProcessHandle,
        cleanup_grace_ms: u64,
    ) -> Result<Option<ExitInfo>, ProcessError> {
        if let Some(exit) = self.completed_exit(handle)? {
            return Ok(Some(exit));
        }
        if !self.live_leader_exited(handle)? {
            return Ok(None);
        }
        match self.drive_until_reaped(
            handle,
            Duration::from_millis(cleanup_grace_ms),
            Some(libc::SIGKILL),
        )? {
            Some(exit) => Ok(Some(exit)),
            None => Err(ProcessError::StopTimeout {
                child: handle.identity.pid,
                timeout_ms: cleanup_grace_ms,
            }),
        }
    }

    /// Repeatedly advance one handle until it is reaped and its owned group
    /// is ESRCH (or `timeout`). `resend_signal` re-sends an escalation signal
    /// while the leader is still unreaped (pinned pid/pgid).
    fn drive_until_reaped(
        &mut self,
        handle: ProcessHandle,
        timeout: Duration,
        resend_signal: Option<i32>,
    ) -> Result<Option<ExitInfo>, ProcessError> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(exit) = self.completed_exit(handle)? {
                return Ok(Some(exit));
            }
            let advance = {
                let Some(process) = self.live.get_mut(&handle.key) else {
                    return Err(ProcessError::UnknownProcess { key: handle.key });
                };
                if process.identity != handle.identity {
                    return Err(ProcessError::IdentityMismatch {
                        expected: handle.identity,
                        actual: process.identity,
                    });
                }
                process.advance()?
            };
            match advance {
                ReapAdvance::Done(exit) => {
                    self.complete_handle(handle, exit);
                    return Ok(Some(exit));
                }
                ReapAdvance::Running | ReapAdvance::PendingGroup => {
                    if let Some(signal) = resend_signal {
                        let _ = self.send_signal(handle, signal, true)?;
                    }
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let remaining = deadline.saturating_duration_since(now);
            let slice = remaining
                .min(Duration::from_millis(5))
                .max(Duration::from_millis(1));
            std::thread::sleep(slice);
        }
    }

    /// Wait without signaling or reaping until the leader has exited and its
    /// owned group has no other members. Used for the SIGTERM grace period.
    fn wait_exited_and_group_clear(
        &mut self,
        handle: ProcessHandle,
        timeout: Duration,
    ) -> Result<bool, ProcessError> {
        let deadline = Instant::now() + timeout;
        loop {
            if self.completed_exit(handle)?.is_some() {
                return Ok(true);
            }
            let (leader_exited, group_clear) = {
                let Some(process) = self.live.get(&handle.key) else {
                    return Err(ProcessError::UnknownProcess { key: handle.key });
                };
                if process.identity != handle.identity {
                    return Err(ProcessError::IdentityMismatch {
                        expected: handle.identity,
                        actual: process.identity,
                    });
                }
                let leader_exited = process.leader_exited()?;
                let group_clear = if !leader_exited {
                    false
                } else if !process.own_process_group {
                    true
                } else if process.reaped_exit.is_some() {
                    !process_group_exists(process.identity.pid)?
                } else {
                    process_group_other_members(process.identity.pid, process.identity.pid)? == 0
                };
                (leader_exited, group_clear)
            };
            if leader_exited && group_clear {
                return Ok(true);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            let remaining = deadline.saturating_duration_since(now);
            if leader_exited {
                let slice = remaining
                    .min(Duration::from_millis(5))
                    .max(Duration::from_millis(1));
                std::thread::sleep(slice);
            } else {
                let pidfd_raw = self.live_pidfd_raw(handle)?;
                self.wait_pidfd_tick(handle, pidfd_raw, remaining.min(Duration::from_millis(20)))?;
            }
        }
    }

    /// Wait until `ready()` reports true, the process exits, or the timeout
    /// expires. The process is polled synchronously on its pidfd (no
    /// per-sandbox thread). On deadline expiry the child and its owned group
    /// are SIGKILLed and reaped before returning [`ProcessError::ReadyTimeout`];
    /// on early exit the group is cleaned and reaped before
    /// [`ProcessError::ChildExited`] is returned.
    pub fn wait_ready<F>(
        &mut self,
        handle: ProcessHandle,
        policy: &ReadyPolicy,
        mut ready: F,
    ) -> Result<ReadyInfo, ProcessError>
    where
        F: FnMut() -> bool,
    {
        self.wait_ready_with(handle, policy, |_| ready())
    }

    /// Same as [`ProcessSupervisor::wait_ready`], passing the handle to the
    /// readiness predicate (for probes that log or inspect identity).
    /// Early exit is detected through the single reaper while waiting.
    pub fn wait_ready_with<F>(
        &mut self,
        handle: ProcessHandle,
        policy: &ReadyPolicy,
        mut ready: F,
    ) -> Result<ReadyInfo, ProcessError>
    where
        F: FnMut(&ProcessHandle) -> bool,
    {
        let started = Instant::now();
        let deadline = started + Duration::from_millis(policy.timeout_ms);
        let poll_interval = Duration::from_millis(policy.poll_interval_ms.max(1));
        let mut attempts = 0u32;
        loop {
            if let Some(exit) = self.exited_and_reaped(handle, DEFAULT_KILL_REAP_WAIT_MS)? {
                return Err(ProcessError::ChildExited {
                    child: handle.identity.pid,
                    status: exit.status_code(),
                });
            }
            let pidfd_raw = self.live_pidfd_raw(handle)?;
            attempts = attempts.saturating_add(1);
            if ready(&handle) {
                if let Some(exit) = self.exited_and_reaped(handle, DEFAULT_KILL_REAP_WAIT_MS)? {
                    return Err(ProcessError::ChildExited {
                        child: handle.identity.pid,
                        status: exit.status_code(),
                    });
                }
                return Ok(ReadyInfo {
                    waited_ms: elapsed_ms(started.elapsed()),
                    attempts,
                });
            }
            let now = Instant::now();
            if now >= deadline {
                if let Some(exit) = self.exited_and_reaped(handle, DEFAULT_KILL_REAP_WAIT_MS)? {
                    return Err(ProcessError::ChildExited {
                        child: handle.identity.pid,
                        status: exit.status_code(),
                    });
                }
                self.force_kill(handle, DEFAULT_KILL_REAP_WAIT_MS)?;
                return Err(ProcessError::ReadyTimeout {
                    phase: policy.phase.clone(),
                    timeout_ms: policy.timeout_ms,
                });
            }
            let remaining = deadline.saturating_duration_since(now);
            let slice = remaining.min(poll_interval);
            self.wait_pidfd_tick(handle, pidfd_raw, slice)?;
        }
    }

    /// Wait for a process to exit up to `timeout`, reaping through the single
    /// reaper and waiting for any owned process group to be ESRCH. Returns
    /// `None` on timeout (the child stays supervised).
    pub fn wait_exit(
        &mut self,
        handle: ProcessHandle,
        timeout: Duration,
    ) -> Result<Option<ExitInfo>, ProcessError> {
        if let Some(exit) = self.reap(handle)? {
            return Ok(Some(exit));
        }
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(exit) = self.reap(handle)? {
                return Ok(Some(exit));
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let remaining = deadline.saturating_duration_since(now);
            if self.live_leader_exited(handle)? {
                let slice = remaining
                    .min(Duration::from_millis(5))
                    .max(Duration::from_millis(1));
                std::thread::sleep(slice);
            } else {
                let pidfd_raw = self.live_pidfd_raw(handle)?;
                self.wait_pidfd_tick(handle, pidfd_raw, remaining)?;
            }
        }
    }

    fn wait_pidfd_tick(
        &self,
        handle: ProcessHandle,
        pidfd_raw: i32,
        slice: Duration,
    ) -> Result<(), ProcessError> {
        let millis = slice.as_millis().max(1).min(i32::MAX as u128);
        let mut pfd = libc::pollfd {
            fd: pidfd_raw,
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            let rc = unsafe { libc::poll(&mut pfd as *mut libc::pollfd, 1, millis as i32) };
            if rc >= 0 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(ProcessError::WaitFailed {
                child: handle.identity.pid,
                reason: format!("poll pidfd: {error}"),
            });
        }
    }

    fn send_signal(
        &mut self,
        handle: ProcessHandle,
        signal: i32,
        group: bool,
    ) -> Result<bool, ProcessError> {
        if self.completed_exit(handle)?.is_some() {
            return Ok(false);
        }
        let Some(process) = self.live.get(&handle.key) else {
            return Err(ProcessError::UnknownProcess { key: handle.key });
        };
        if process.identity != handle.identity {
            return Err(ProcessError::IdentityMismatch {
                expected: handle.identity,
                actual: process.identity,
            });
        }
        // Once the leader has been reaped the numeric pgid could be reused;
        // never signal it. Only ESRCH waiting is allowed after this point.
        if process.reaped_exit.is_some() {
            return Ok(false);
        }
        let identity = process.identity;
        let pid = identity.pid;
        let pidfd_raw = process.pidfd.as_raw_fd();
        let own_process_group = process.own_process_group;
        match observe_process(&identity)? {
            ProcessObservation::Running { .. } => {
                match pidfd_send_signal_fd(pidfd_raw, signal) {
                    Ok(()) => {}
                    Err(error) if error.raw_os_error() == Some(libc::ESRCH) => return Ok(false),
                    Err(error) => {
                        return Err(ProcessError::SignalFailed {
                            child: pid,
                            signal,
                            reason: format!("pidfd_send_signal: {error}"),
                        })
                    }
                }
                if group && own_process_group {
                    match signal_process_group(pid, signal) {
                        Ok(()) => {}
                        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
                        Err(error) => {
                            return Err(ProcessError::SignalFailed {
                                child: pid,
                                signal,
                                reason: format!("kill(-{pid}): {error}"),
                            })
                        }
                    }
                }
                Ok(true)
            }
            ProcessObservation::Zombie { .. } => {
                // The unreaped leader still pins the pid, so its process
                // group id cannot have been reused; descendants can still be
                // signalled safely through the group.
                if group && own_process_group {
                    match signal_process_group(pid, signal) {
                        Ok(()) => Ok(true),
                        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(false),
                        Err(error) => Err(ProcessError::SignalFailed {
                            child: pid,
                            signal,
                            reason: format!("kill(-{pid}): {error}"),
                        }),
                    }
                } else {
                    Ok(false)
                }
            }
            ProcessObservation::Gone => Ok(false),
            ProcessObservation::PidReused {
                observed_start_time_ticks,
                ..
            } => Err(ProcessError::PidReused {
                recorded: identity,
                observed_start_time_ticks,
            }),
        }
    }

    fn force_kill(
        &mut self,
        handle: ProcessHandle,
        kill_grace_ms: u64,
    ) -> Result<ExitInfo, ProcessError> {
        if let Some(exit) = self.reap(handle)? {
            return Ok(exit);
        }
        let _ = self.send_signal(handle, libc::SIGKILL, true)?;
        match self.drive_until_reaped(
            handle,
            Duration::from_millis(kill_grace_ms),
            Some(libc::SIGKILL),
        )? {
            Some(exit) => Ok(exit),
            None => Err(ProcessError::StopTimeout {
                child: handle.identity.pid,
                timeout_ms: kill_grace_ms,
            }),
        }
    }

    /// Graceful stop: SIGTERM (process and, when configured, its group),
    /// wait `term_grace_ms` for both leader exit and owned-group descendants
    /// to clear, then escalate to SIGKILL on the leader and its owned group
    /// and wait `kill_grace_ms` until the group is ESRCH; the leader is only
    /// reaped/deleted after that cleanup. A leader that exited (zombie)
    /// before the call still has its owned group cleaned.
    pub fn stop(
        &mut self,
        handle: ProcessHandle,
        policy: &StopPolicy,
    ) -> Result<StopOutcome, ProcessError> {
        if let Some(exit) = self.completed_exit(handle)? {
            return Ok(StopOutcome {
                handle,
                already_exited: true,
                term_signal_sent: false,
                kill_signal_sent: false,
                escalated: false,
                exit,
            });
        }
        let (leader_exited_at_entry, group_clear_at_entry) = {
            let Some(process) = self.live.get(&handle.key) else {
                return Err(ProcessError::UnknownProcess { key: handle.key });
            };
            if process.identity != handle.identity {
                return Err(ProcessError::IdentityMismatch {
                    expected: handle.identity,
                    actual: process.identity,
                });
            }
            let leader_exited = process.leader_exited()?;
            let group_clear = if leader_exited {
                process.leader_exited_and_group_clear()?
            } else {
                false
            };
            (leader_exited, group_clear)
        };
        if leader_exited_at_entry && group_clear_at_entry {
            match self.drive_until_reaped(
                handle,
                Duration::from_millis(DEFAULT_KILL_REAP_WAIT_MS),
                None,
            )? {
                Some(exit) => {
                    return Ok(StopOutcome {
                        handle,
                        already_exited: true,
                        term_signal_sent: false,
                        kill_signal_sent: false,
                        escalated: false,
                        exit,
                    })
                }
                None => {
                    return Err(ProcessError::StopTimeout {
                        child: handle.identity.pid,
                        timeout_ms: DEFAULT_KILL_REAP_WAIT_MS,
                    })
                }
            }
        }
        let term_sent = self.send_signal(handle, libc::SIGTERM, policy.signal_process_group)?;
        let term_done =
            self.wait_exited_and_group_clear(handle, Duration::from_millis(policy.term_grace_ms))?;
        if term_done {
            match self.drive_until_reaped(
                handle,
                Duration::from_millis(DEFAULT_KILL_REAP_WAIT_MS),
                None,
            )? {
                Some(exit) => {
                    return Ok(StopOutcome {
                        handle,
                        already_exited: false,
                        term_signal_sent: term_sent,
                        kill_signal_sent: false,
                        escalated: false,
                        exit,
                    })
                }
                None => {
                    return Err(ProcessError::StopTimeout {
                        child: handle.identity.pid,
                        timeout_ms: DEFAULT_KILL_REAP_WAIT_MS,
                    })
                }
            }
        }
        // Escalate on the leader and always on the owned process group,
        // even if the leader exited during the TERM grace period.
        let kill_sent = self.send_signal(handle, libc::SIGKILL, true)?;
        match self.drive_until_reaped(
            handle,
            Duration::from_millis(policy.kill_grace_ms),
            Some(libc::SIGKILL),
        )? {
            Some(exit) => Ok(StopOutcome {
                handle,
                already_exited: false,
                term_signal_sent: term_sent,
                kill_signal_sent: kill_sent,
                escalated: true,
                exit,
            }),
            None => Err(ProcessError::StopTimeout {
                child: handle.identity.pid,
                timeout_ms: policy.kill_grace_ms,
            }),
        }
    }

    /// Immediate SIGKILL on the process and its owned process group, bounded
    /// wait until the leader is reaped and the group is ESRCH.
    pub fn kill(
        &mut self,
        handle: ProcessHandle,
        kill_grace_ms: u64,
    ) -> Result<StopOutcome, ProcessError> {
        if let Some(exit) = self.completed_exit(handle)? {
            return Ok(StopOutcome {
                handle,
                already_exited: true,
                term_signal_sent: false,
                kill_signal_sent: false,
                escalated: false,
                exit,
            });
        }
        let (leader_exited_at_entry, group_clear_at_entry) = {
            let Some(process) = self.live.get(&handle.key) else {
                return Err(ProcessError::UnknownProcess { key: handle.key });
            };
            if process.identity != handle.identity {
                return Err(ProcessError::IdentityMismatch {
                    expected: handle.identity,
                    actual: process.identity,
                });
            }
            let leader_exited = process.leader_exited()?;
            let group_clear = if leader_exited {
                process.leader_exited_and_group_clear()?
            } else {
                false
            };
            (leader_exited, group_clear)
        };
        if leader_exited_at_entry && group_clear_at_entry {
            match self.drive_until_reaped(
                handle,
                Duration::from_millis(kill_grace_ms.max(1)),
                None,
            )? {
                Some(exit) => {
                    return Ok(StopOutcome {
                        handle,
                        already_exited: true,
                        term_signal_sent: false,
                        kill_signal_sent: false,
                        escalated: false,
                        exit,
                    })
                }
                None => {
                    return Err(ProcessError::StopTimeout {
                        child: handle.identity.pid,
                        timeout_ms: kill_grace_ms,
                    })
                }
            }
        }
        let kill_sent = self.send_signal(handle, libc::SIGKILL, true)?;
        match self.drive_until_reaped(
            handle,
            Duration::from_millis(kill_grace_ms),
            Some(libc::SIGKILL),
        )? {
            Some(exit) => Ok(StopOutcome {
                handle,
                already_exited: false,
                term_signal_sent: false,
                kill_signal_sent: kill_sent,
                escalated: false,
                exit,
            }),
            None => Err(ProcessError::StopTimeout {
                child: handle.identity.pid,
                timeout_ms: kill_grace_ms,
            }),
        }
    }
}

impl Drop for ProcessSupervisor {
    fn drop(&mut self) {
        let entries = std::mem::take(&mut self.live);
        for (_, mut process) in entries {
            if !process.kill_on_drop {
                continue;
            }
            let pid = process.identity.pid;
            let deadline = Instant::now() + Duration::from_millis(DEFAULT_KILL_REAP_WAIT_MS);
            if process.reaped_exit.is_none() {
                // The pidfd refers to the exact spawned process; group
                // signals are only sent while the unreaped leader pins the
                // pgid and the recorded identity still matches /proc.
                let _ = pidfd_send_signal_fd(process.pidfd.as_raw_fd(), libc::SIGKILL);
                if process.own_process_group {
                    match observe_process(&process.identity) {
                        Ok(ProcessObservation::Running { .. })
                        | Ok(ProcessObservation::Zombie { .. }) => {
                            let _ = process.signal_group_while_unreaped(libc::SIGKILL);
                        }
                        Ok(ProcessObservation::Gone) | Ok(ProcessObservation::PidReused { .. }) => {
                        }
                        Err(_) => {}
                    }
                }
            }
            loop {
                let leader_exited = process.leader_exited().unwrap_or(false);
                if leader_exited {
                    let others = if !process.own_process_group {
                        0
                    } else if process.reaped_exit.is_some() {
                        if process_group_exists(pid).unwrap_or(false) {
                            1
                        } else {
                            0
                        }
                    } else {
                        process_group_other_members(pid, pid).unwrap_or(0)
                    };
                    if others > 0 {
                        if process.reaped_exit.is_none() {
                            let _ = process.signal_group_while_unreaped(libc::SIGKILL);
                        }
                    } else {
                        if process.reaped_exit.is_none() {
                            let _ = process.reap_leader();
                        }
                        let group_gone = !process.own_process_group
                            || !process_group_exists(pid).unwrap_or(false);
                        if group_gone {
                            break;
                        }
                    }
                } else {
                    let _ = pidfd_send_signal_fd(process.pidfd.as_raw_fd(), libc::SIGKILL);
                    if process.own_process_group && process.reaped_exit.is_none() {
                        let _ = process.signal_group_while_unreaped(libc::SIGKILL);
                    }
                }
                if Instant::now() >= deadline {
                    if process.reaped_exit.is_none() {
                        if let Some(child) = &mut process.child {
                            let _ = child.kill();
                            let _ = child.wait();
                        } else {
                            let _ = pidfd_send_signal_fd(process.pidfd.as_raw_fd(), libc::SIGKILL);
                            let _ = process.reap_leader();
                        }
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

fn cleanup_failed_spawn(child: &mut Child, pidfd: Option<&OwnedFd>, own_process_group: bool) {
    let pid = child.id();
    if own_process_group {
        let _ = signal_process_group(pid, libc::SIGKILL);
    }
    if let Some(pidfd) = pidfd {
        let _ = pidfd_send_signal_fd(pidfd.as_raw_fd(), libc::SIGKILL);
    } else {
        let _ = child.kill();
    }
    let _ = child.wait();
}

fn elapsed_ms(elapsed: Duration) -> u64 {
    elapsed.as_millis().min(u64::MAX as u128) as u64
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Non-blocking runtime lease (flock)
// ---------------------------------------------------------------------------

/// Informational metadata written into a lease file by its holder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseHolder {
    pub holder: String,
    pub pid: u32,
    pub start_time_ticks: u64,
}

/// Non-blocking exclusive runtime lease backed by `flock(LOCK_EX|LOCK_NB)`.
/// The lock is held for the lifetime of this value (kernel-released on crash)
/// and its metadata is informational only.
#[derive(Debug)]
pub struct RuntimeLease {
    path: PathBuf,
    file: Option<File>,
    holder: LeaseHolder,
}

impl RuntimeLease {
    /// Acquire the lease immediately; never blocks. A held lease returns
    /// [`ProcessError::WriterLeaseHeld`] with the best-effort holder metadata.
    pub fn acquire(
        path: impl Into<PathBuf>,
        holder: impl Into<String>,
    ) -> Result<Self, ProcessError> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|error| ProcessError::LeaseIo {
                    path: path.display().to_string(),
                    reason: format!("create parent: {error}"),
                })?;
            }
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .map_err(|error| ProcessError::LeaseIo {
                path: path.display().to_string(),
                reason: error.to_string(),
            })?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                let existing = read_lease_holder(&path).ok().flatten();
                return Err(ProcessError::WriterLeaseHeld {
                    path: path.display().to_string(),
                    holder: existing,
                });
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(ProcessError::LeaseIo {
                    path: path.display().to_string(),
                    reason: format!("flock: {error}"),
                })
            }
        }
        let holder_name = holder.into();
        let pid = std::process::id();
        let start_time_ticks = process_identity(pid)
            .map(|identity| identity.start_time_ticks)
            .unwrap_or(0);
        let holder = LeaseHolder {
            holder: holder_name,
            pid,
            start_time_ticks,
        };
        let mut bytes = serde_json::to_vec(&holder).map_err(|error| ProcessError::LeaseIo {
            path: path.display().to_string(),
            reason: format!("serialize holder: {error}"),
        })?;
        bytes.push(b'\n');
        if let Err(error) = write_lease_metadata(&mut file, &bytes) {
            return Err(ProcessError::LeaseIo {
                path: path.display().to_string(),
                reason: error.to_string(),
            });
        }
        Ok(Self {
            path,
            file: Some(file),
            holder,
        })
    }

    /// Acquire `dir/runtime.lease`.
    pub fn acquire_in_dir(dir: &Path, holder: impl Into<String>) -> Result<Self, ProcessError> {
        Self::acquire(dir.join(RUNTIME_LEASE_FILE), holder)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn holder(&self) -> &LeaseHolder {
        &self.holder
    }

    pub fn is_held(&self) -> bool {
        self.file.is_some()
    }

    /// Release the lease explicitly (dropping also releases it).
    pub fn release(mut self) -> Result<(), ProcessError> {
        self.file.take();
        Ok(())
    }
}

impl Drop for RuntimeLease {
    fn drop(&mut self) {
        self.file.take();
    }
}

fn write_lease_metadata(file: &mut File, bytes: &[u8]) -> io::Result<()> {
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(bytes)?;
    file.sync_data()
}

/// Read lease metadata without acquiring or validating the lock.
pub fn read_lease_holder(path: &Path) -> Result<Option<LeaseHolder>, ProcessError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(ProcessError::LeaseIo {
                path: path.display().to_string(),
                reason: error.to_string(),
            })
        }
    };
    let mut bytes = Vec::new();
    file.take(MAX_LEASE_METADATA_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| ProcessError::LeaseIo {
            path: path.display().to_string(),
            reason: error.to_string(),
        })?;
    if bytes.len() as u64 > MAX_LEASE_METADATA_BYTES {
        return Err(ProcessError::LeaseIo {
            path: path.display().to_string(),
            reason: format!("lease metadata exceeds {MAX_LEASE_METADATA_BYTES} bytes"),
        });
    }
    if bytes.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Ok(None);
    }
    let holder =
        serde_json::from_slice::<LeaseHolder>(&bytes).map_err(|error| ProcessError::LeaseIo {
            path: path.display().to_string(),
            reason: format!("parse lease metadata: {error}"),
        })?;
    Ok(Some(holder))
}

// ---------------------------------------------------------------------------
// Rebuildable process-state cache
// ---------------------------------------------------------------------------

/// Lifecycle status recorded for a process entry in the rebuildable cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessStateStatus {
    Starting,
    Running,
    Stopping,
    Exited,
    Failed,
    Stopped,
}

/// One process entry inside a sandbox's process-state record: role/key,
/// identity (`pid` + `start_time_ticks`), status, optional per-process
/// socket, and an extensible rebuildable `extra` payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessRecord {
    pub key: String,
    pub role: String,
    pub status: ProcessStateStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<ProcessIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<serde_json::Value>,
}

impl ProcessRecord {
    pub fn new(
        key: impl Into<String>,
        role: impl Into<String>,
        status: ProcessStateStatus,
    ) -> Self {
        Self {
            key: key.into(),
            role: role.into(),
            status,
            identity: None,
            socket: None,
            extra: None,
        }
    }

    pub fn with_identity(mut self, identity: ProcessIdentity) -> Self {
        self.identity = Some(identity);
        self
    }

    pub fn with_socket(mut self, socket: impl Into<PathBuf>) -> Self {
        self.socket = Some(socket.into());
        self
    }

    pub fn with_extra(mut self, extra: serde_json::Value) -> Self {
        self.extra = Some(extra);
        self
    }

    pub fn validate(&self) -> Result<(), ProcessError> {
        if self.key.is_empty() {
            return Err(ProcessError::InvalidStateRecord {
                reason: "process key must not be empty".into(),
            });
        }
        if self.role.is_empty() {
            return Err(ProcessError::InvalidStateRecord {
                reason: "process role must not be empty".into(),
            });
        }
        if let Some(identity) = &self.identity {
            validate_identity(identity).map_err(|error| ProcessError::InvalidStateRecord {
                reason: error.to_string(),
            })?;
        }
        if matches!(
            self.status,
            ProcessStateStatus::Running | ProcessStateStatus::Stopping
        ) && self.identity.is_none()
        {
            return Err(ProcessError::InvalidStateRecord {
                reason: format!(
                    "process '{}' status {:?} requires a recorded process identity",
                    self.key, self.status
                ),
            });
        }
        if let Some(socket) = &self.socket {
            validate_socket_path(socket).map_err(|error| ProcessError::InvalidStateRecord {
                reason: error.to_string(),
            })?;
        }
        Ok(())
    }
}

/// Minimal rebuildable process-state record for one sandbox: sandbox/generation
/// handles, one or more process entries (for example `nydusd` and
/// `firecracker`), a sandbox socket hint, and an extensible `cache` payload
/// (RuntimeCacheState/receipts/recorded_operations are caches; CAS stays the
/// only committed truth). Everything here can be discarded and rebuilt from
/// live processes + CAS after a crash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessStateRecord {
    pub format: u32,
    pub sandbox_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub processes: Vec<ProcessRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<serde_json::Value>,
    pub updated_unix_ms: u64,
}

impl ProcessStateRecord {
    pub fn new(sandbox_id: impl Into<String>) -> Self {
        Self {
            format: PROCESS_STATE_FORMAT_VERSION,
            sandbox_id: sandbox_id.into(),
            generation: None,
            processes: Vec::new(),
            socket: None,
            cache: None,
            updated_unix_ms: now_unix_ms(),
        }
    }

    pub fn with_generation(mut self, generation: u64) -> Self {
        self.generation = Some(generation);
        self
    }

    pub fn with_process(mut self, process: ProcessRecord) -> Self {
        self.processes.push(process);
        self
    }

    pub fn push_process(&mut self, process: ProcessRecord) {
        self.processes.push(process);
    }

    pub fn with_socket(mut self, socket: impl Into<PathBuf>) -> Self {
        self.socket = Some(socket.into());
        self
    }

    pub fn with_cache(mut self, cache: serde_json::Value) -> Self {
        self.cache = Some(cache);
        self
    }

    pub fn process(&self, key: &str) -> Option<&ProcessRecord> {
        self.processes.iter().find(|process| process.key == key)
    }

    pub fn process_mut(&mut self, key: &str) -> Option<&mut ProcessRecord> {
        self.processes.iter_mut().find(|process| process.key == key)
    }

    pub fn touch(&mut self) {
        self.updated_unix_ms = now_unix_ms();
    }

    pub fn validate(&self) -> Result<(), ProcessError> {
        if self.format != PROCESS_STATE_FORMAT_VERSION {
            return Err(ProcessError::InvalidStateRecord {
                reason: format!(
                    "unsupported format {} (expected {PROCESS_STATE_FORMAT_VERSION})",
                    self.format
                ),
            });
        }
        if self.sandbox_id.is_empty() {
            return Err(ProcessError::InvalidStateRecord {
                reason: "sandbox_id must not be empty".into(),
            });
        }
        if let Some(generation) = self.generation {
            if generation == 0 {
                return Err(ProcessError::InvalidStateRecord {
                    reason: "generation must be non-zero when present".into(),
                });
            }
        }
        let mut keys = BTreeMap::new();
        for process in &self.processes {
            process.validate()?;
            if keys.insert(process.key.as_str(), ()).is_some() {
                return Err(ProcessError::InvalidStateRecord {
                    reason: format!("duplicate process key '{}'", process.key),
                });
            }
        }
        if let Some(socket) = &self.socket {
            validate_socket_path(socket).map_err(|error| ProcessError::InvalidStateRecord {
                reason: error.to_string(),
            })?;
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct ProcessStateLock {
    _file: File,
}

/// Atomic process-state cache store (`tmp → fsync → rename → dir fsync`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessStateStore {
    path: PathBuf,
}

impl ProcessStateStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn in_dir(dir: &Path) -> Self {
        Self::new(dir.join(PROCESS_STATE_FILE))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn lock(&self) -> Result<ProcessStateLock, ProcessError> {
        let dir = self.path.parent().ok_or_else(|| ProcessError::StateIo {
            path: self.path.display().to_string(),
            reason: "state path has no parent directory".into(),
        })?;
        fs::create_dir_all(dir).map_err(|error| ProcessError::StateIo {
            path: self.path.display().to_string(),
            reason: format!("create parent: {error}"),
        })?;
        let path = dir.join("process-state.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .map_err(|error| ProcessError::StateIo {
                path: path.display().to_string(),
                reason: format!("open state lock: {error}"),
            })?;
        file.lock().map_err(|error| ProcessError::StateIo {
            path: path.display().to_string(),
            reason: format!("lock state: {error}"),
        })?;
        Ok(ProcessStateLock { _file: file })
    }

    /// Atomically replace the state record. A crash leaves the previous
    /// record or the complete new record, never a truncated body.
    pub fn write(&self, record: &ProcessStateRecord) -> Result<(), ProcessError> {
        let _guard = self.lock()?;
        self.write_locked(record)
    }

    pub(crate) fn write_locked(&self, record: &ProcessStateRecord) -> Result<(), ProcessError> {
        record.validate()?;
        let mut bytes = serde_json::to_vec(record).map_err(|error| ProcessError::StateIo {
            path: self.path.display().to_string(),
            reason: format!("serialize: {error}"),
        })?;
        bytes.push(b'\n');
        if bytes.len() as u64 > MAX_PROCESS_STATE_BYTES {
            return Err(ProcessError::InvalidStateRecord {
                reason: format!(
                    "record is {} bytes, over the {MAX_PROCESS_STATE_BYTES}-byte cap",
                    bytes.len()
                ),
            });
        }
        let dir = self.path.parent().ok_or_else(|| ProcessError::StateIo {
            path: self.path.display().to_string(),
            reason: "state path has no parent directory".into(),
        })?;
        fs::create_dir_all(dir).map_err(|error| ProcessError::StateIo {
            path: self.path.display().to_string(),
            reason: format!("create parent: {error}"),
        })?;
        let file_name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("process-state");
        let counter = TMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let tmp = dir.join(format!(
            ".{file_name}.tmp.{}.{}",
            std::process::id(),
            counter
        ));
        let write_result = (|| -> io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp, &self.path)?;
            File::open(dir)?.sync_all()?;
            Ok(())
        })();
        if let Err(error) = write_result {
            let _ = fs::remove_file(&tmp);
            return Err(ProcessError::StateIo {
                path: self.path.display().to_string(),
                reason: error.to_string(),
            });
        }
        Ok(())
    }

    /// Read and strictly validate the cache record. `NotFound` is `Ok(None)`;
    /// malformed JSON/fields yield `StateCorrupt`; an unknown format version
    /// yields `StateUnsupportedVersion`.
    pub fn read(&self) -> Result<Option<ProcessStateRecord>, ProcessError> {
        let file = match File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(ProcessError::StateIo {
                    path: self.path.display().to_string(),
                    reason: error.to_string(),
                })
            }
        };
        let metadata = file.metadata().map_err(|error| ProcessError::StateIo {
            path: self.path.display().to_string(),
            reason: error.to_string(),
        })?;
        if metadata.len() > MAX_PROCESS_STATE_BYTES {
            return Err(ProcessError::StateCorrupt {
                path: self.path.display().to_string(),
                reason: format!(
                    "state file is {} bytes, over the {MAX_PROCESS_STATE_BYTES}-byte cap",
                    metadata.len()
                ),
            });
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take(MAX_PROCESS_STATE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| ProcessError::StateIo {
                path: self.path.display().to_string(),
                reason: error.to_string(),
            })?;
        if bytes.len() as u64 > MAX_PROCESS_STATE_BYTES {
            return Err(ProcessError::StateCorrupt {
                path: self.path.display().to_string(),
                reason: format!("state file exceeds {MAX_PROCESS_STATE_BYTES} bytes"),
            });
        }
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|error| ProcessError::StateCorrupt {
                path: self.path.display().to_string(),
                reason: format!("malformed JSON: {error}"),
            })?;
        let record: ProcessStateRecord =
            serde_json::from_value(value).map_err(|error| ProcessError::StateCorrupt {
                path: self.path.display().to_string(),
                reason: format!("invalid record shape: {error}"),
            })?;
        if record.format != PROCESS_STATE_FORMAT_VERSION {
            return Err(ProcessError::StateUnsupportedVersion {
                path: self.path.display().to_string(),
                version: record.format,
            });
        }
        record
            .validate()
            .map_err(|error| ProcessError::StateCorrupt {
                path: self.path.display().to_string(),
                reason: error.to_string(),
            })?;
        Ok(Some(record))
    }

    /// Remove the cache record. Returns false if it was already absent.
    pub fn remove(&self) -> Result<bool, ProcessError> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(ProcessError::StateIo {
                path: self.path.display().to_string(),
                reason: error.to_string(),
            }),
        }
    }
}

// ---------------------------------------------------------------------------
// Recovery classification (stale state, zombies, PID reuse, stale socket)
// ---------------------------------------------------------------------------

/// File-level recovery classification of the rebuildable process-state cache.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessStateRecovery {
    NoState,
    CorruptState { path: PathBuf, reason: String },
    Present { record: ProcessStateRecord },
}

impl ProcessStateRecovery {
    pub fn record(&self) -> Option<&ProcessStateRecord> {
        match self {
            ProcessStateRecovery::Present { record } => Some(record),
            ProcessStateRecovery::NoState | ProcessStateRecovery::CorruptState { .. } => None,
        }
    }

    pub fn is_corrupt(&self) -> bool {
        matches!(self, ProcessStateRecovery::CorruptState { .. })
    }
}

/// Per-process recovery classification. Any entry with an identity is
/// always checked against `/proc`, even when the cached status is terminal
/// (`Exited`/`Failed`/`Stopped`): only a missing identity or a Gone process
/// with a terminal status maps to `Stopped`; `Alive`/`Zombie`/`Exited`/
/// `PidReused` expose the real observation. A terminal cached status that
/// disagrees with a live/zombie/reused process is marked `needs_rebuild`.
/// PID reuse (same pid, different start tick) is reported and never
/// signalled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessRecovery {
    Stopped {
        record: ProcessRecord,
    },
    Alive {
        record: ProcessRecord,
        identity: ProcessIdentity,
    },
    Exited {
        record: ProcessRecord,
    },
    Zombie {
        record: ProcessRecord,
        identity: ProcessIdentity,
    },
    PidReused {
        record: ProcessRecord,
        recorded: ProcessIdentity,
        observed_start_time_ticks: u64,
    },
}

impl ProcessRecovery {
    pub fn record(&self) -> &ProcessRecord {
        match self {
            ProcessRecovery::Stopped { record }
            | ProcessRecovery::Alive { record, .. }
            | ProcessRecovery::Exited { record }
            | ProcessRecovery::Zombie { record, .. }
            | ProcessRecovery::PidReused { record, .. } => record,
        }
    }

    pub fn key(&self) -> &str {
        &self.record().key
    }

    pub fn is_alive(&self) -> bool {
        matches!(self, ProcessRecovery::Alive { .. })
    }

    /// True when the cached entry cannot be trusted as a running process and
    /// must be rebuilt/cleared before a new generation is recorded. This
    /// includes a terminal cached status that still refers to a live
    /// process (`Alive` + terminal status is inconsistent with `/proc`).
    pub fn needs_rebuild(&self) -> bool {
        match self {
            ProcessRecovery::Exited { .. }
            | ProcessRecovery::Zombie { .. }
            | ProcessRecovery::PidReused { .. } => true,
            ProcessRecovery::Alive { record, .. } => is_terminal_status(record.status),
            ProcessRecovery::Stopped { .. } => false,
        }
    }
}

/// Unix socket probe outcome.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SocketProbe {
    Absent,
    Live,
    Stale,
    NotSocket { reason: String },
}

/// Combined recovery report: file-level classification, per-process
/// classifications, and optional socket probe. Read-only; callers decide
/// whether to remove a stale socket and rewrite the record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessRecoveryReport {
    pub state: ProcessStateRecovery,
    pub processes: Vec<ProcessRecovery>,
    pub socket_path: Option<PathBuf>,
    pub socket: Option<SocketProbe>,
}

impl ProcessRecoveryReport {
    pub fn record(&self) -> Option<&ProcessStateRecord> {
        self.state.record()
    }

    pub fn process(&self, key: &str) -> Option<&ProcessRecovery> {
        self.processes.iter().find(|process| process.key() == key)
    }

    pub fn any_alive(&self) -> bool {
        self.processes.iter().any(ProcessRecovery::is_alive)
    }

    pub fn needs_rebuild(&self) -> bool {
        self.state.is_corrupt() || self.processes.iter().any(ProcessRecovery::needs_rebuild)
    }
}

fn is_terminal_status(status: ProcessStateStatus) -> bool {
    matches!(
        status,
        ProcessStateStatus::Exited | ProcessStateStatus::Failed | ProcessStateStatus::Stopped
    )
}

fn classify_process_record(record: &ProcessRecord) -> Result<ProcessRecovery, ProcessError> {
    let terminal = is_terminal_status(record.status);
    let Some(identity) = record.identity else {
        return Ok(ProcessRecovery::Stopped {
            record: record.clone(),
        });
    };
    // The cache is never truth: always observe the recorded identity, even
    // when the cached status claims a terminal state.
    match observe_process(&identity)? {
        ProcessObservation::Running { identity } => Ok(ProcessRecovery::Alive {
            record: record.clone(),
            identity,
        }),
        ProcessObservation::Zombie { identity } => Ok(ProcessRecovery::Zombie {
            record: record.clone(),
            identity,
        }),
        ProcessObservation::Gone => {
            if terminal {
                Ok(ProcessRecovery::Stopped {
                    record: record.clone(),
                })
            } else {
                Ok(ProcessRecovery::Exited {
                    record: record.clone(),
                })
            }
        }
        ProcessObservation::PidReused {
            recorded,
            observed_start_time_ticks,
        } => Ok(ProcessRecovery::PidReused {
            record: record.clone(),
            recorded,
            observed_start_time_ticks,
        }),
    }
}

fn recover_state(
    store: &ProcessStateStore,
) -> Result<(ProcessStateRecovery, Vec<ProcessRecovery>), ProcessError> {
    match store.read() {
        Ok(None) => Ok((ProcessStateRecovery::NoState, Vec::new())),
        Ok(Some(record)) => {
            let mut processes = Vec::with_capacity(record.processes.len());
            for process in &record.processes {
                processes.push(classify_process_record(process)?);
            }
            Ok((ProcessStateRecovery::Present { record }, processes))
        }
        Err(ProcessError::StateCorrupt { path, reason }) => Ok((
            ProcessStateRecovery::CorruptState {
                path: PathBuf::from(path),
                reason,
            },
            Vec::new(),
        )),
        Err(ProcessError::StateUnsupportedVersion { path, version }) => Ok((
            ProcessStateRecovery::CorruptState {
                path: PathBuf::from(path),
                reason: format!("unsupported process state format {version}"),
            },
            Vec::new(),
        )),
        Err(error) => Err(error),
    }
}

/// Classify the process-state cache against `/proc`. Never signals any
/// process: a PID-reused record is reported, and the unrelated live process
/// is left untouched.
pub fn recover_process(store: &ProcessStateStore) -> Result<ProcessRecoveryReport, ProcessError> {
    let (state, processes) = recover_state(store)?;
    Ok(ProcessRecoveryReport {
        state,
        processes,
        socket_path: None,
        socket: None,
    })
}

/// Classify process state and probe a socket path (explicit override or the
/// record's cached socket path). Read-only; callers decide whether to remove
/// a stale socket and rewrite the record.
pub fn recover_process_with_socket(
    store: &ProcessStateStore,
    socket_override: Option<&Path>,
) -> Result<ProcessRecoveryReport, ProcessError> {
    let (state, processes) = recover_state(store)?;
    let socket_path = match socket_override {
        Some(path) => Some(path.to_path_buf()),
        None => state.record().and_then(|record| record.socket.clone()),
    };
    let socket = match &socket_path {
        Some(path) => Some(probe_unix_socket(path)?),
        None => None,
    };
    Ok(ProcessRecoveryReport {
        state,
        processes,
        socket_path,
        socket,
    })
}

// ---------------------------------------------------------------------------
// Short Unix socket path helpers and stale-socket probe
// ---------------------------------------------------------------------------

/// Validate a Phase 0-compatible Unix socket path: non-empty, no NUL,
/// absolute, and within the `sockaddr_un` `sun_path` bound.
pub fn validate_socket_path(path: &Path) -> Result<(), ProcessError> {
    let display = path.display().to_string();
    let bytes = path.as_os_str().as_bytes();
    if bytes.is_empty() {
        return Err(ProcessError::SocketPathInvalid {
            path: display,
            reason: "path must not be empty".into(),
        });
    }
    if bytes.contains(&0) {
        return Err(ProcessError::SocketPathInvalid {
            path: display,
            reason: "path contains NUL".into(),
        });
    }
    if !path.is_absolute() {
        return Err(ProcessError::SocketPathInvalid {
            path: display,
            reason: "path must be absolute".into(),
        });
    }
    if bytes.len() > MAX_UNIX_SOCKET_PATH_BYTES {
        return Err(ProcessError::SocketPathTooLong {
            path: display,
            bytes: bytes.len(),
            max_bytes: MAX_UNIX_SOCKET_PATH_BYTES,
        });
    }
    Ok(())
}

/// Create the private (`0700`) socket directory after validating its path.
pub fn ensure_socket_dir(socket_dir: &Path) -> Result<(), ProcessError> {
    validate_socket_path(socket_dir)?;
    fs::create_dir_all(socket_dir).map_err(|error| ProcessError::SocketIo {
        path: socket_dir.display().to_string(),
        reason: error.to_string(),
    })?;
    fs::set_permissions(socket_dir, fs::Permissions::from_mode(0o700)).map_err(|error| {
        ProcessError::SocketIo {
            path: socket_dir.display().to_string(),
            reason: format!("chmod 0700: {error}"),
        }
    })
}

/// Deterministically build a `sun_path`-safe socket path under a validated
/// short `socket_dir`. If `socket_dir/name` fits, it is returned verbatim;
/// otherwise a BLAKE3-derived leaf (`s<hex>.sock`, at least 8 hex digits if
/// the directory leaves enough room) is used, so repeated calls for the same
/// inputs produce the same path. An overly long socket directory that cannot
/// fit even the minimum hashed leaf fails with `SocketPathTooLong`.
pub fn short_socket_path(socket_dir: &Path, name: &str) -> Result<PathBuf, ProcessError> {
    validate_socket_path(socket_dir)?;
    if name.is_empty() {
        return Err(ProcessError::SocketPathInvalid {
            path: socket_dir.join(name).display().to_string(),
            reason: "socket name must not be empty".into(),
        });
    }
    if name.contains('/') || name.as_bytes().contains(&0) || name == "." || name == ".." {
        return Err(ProcessError::SocketPathInvalid {
            path: socket_dir.join(name).display().to_string(),
            reason: "socket name must be a single path component".into(),
        });
    }
    let direct = socket_dir.join(name);
    if direct.as_os_str().as_bytes().len() <= MAX_UNIX_SOCKET_PATH_BYTES {
        return Ok(direct);
    }
    let digest = blake3::hash(name.as_bytes()).to_hex();
    let hex = digest.as_str();
    for prefix in (MIN_HASH_HEX_PREFIX..=MAX_HASH_HEX_PREFIX).rev() {
        let candidate = socket_dir.join(format!("s{}.sock", &hex[..prefix]));
        if candidate.as_os_str().as_bytes().len() <= MAX_UNIX_SOCKET_PATH_BYTES {
            return Ok(candidate);
        }
    }
    for prefix in (MIN_HASH_HEX_PREFIX..=MAX_HASH_HEX_PREFIX).rev() {
        let candidate = socket_dir.join(format!("s{}", &hex[..prefix]));
        if candidate.as_os_str().as_bytes().len() <= MAX_UNIX_SOCKET_PATH_BYTES {
            return Ok(candidate);
        }
    }
    Err(ProcessError::SocketPathTooLong {
        path: direct.display().to_string(),
        bytes: direct.as_os_str().as_bytes().len(),
        max_bytes: MAX_UNIX_SOCKET_PATH_BYTES,
    })
}

/// Probe a path as a Unix socket without removing anything:
/// - `Absent`: path does not exist,
/// - `Live`: it is a socket and a connect succeeds (or would block on a full
///   listener backlog),
/// - `Stale`: it is a socket file whose connect is refused (dead listener),
/// - `NotSocket`: it exists but is not a socket (symlinks are not followed).
pub fn probe_unix_socket(path: &Path) -> Result<SocketProbe, ProcessError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(SocketProbe::Absent),
        Err(error) => {
            return Err(ProcessError::SocketIo {
                path: path.display().to_string(),
                reason: error.to_string(),
            })
        }
    };
    if !metadata.file_type().is_socket() {
        return Ok(SocketProbe::NotSocket {
            reason: "path is not a Unix socket".into(),
        });
    }
    loop {
        match std::os::unix::net::UnixStream::connect(path) {
            Ok(_stream) => return Ok(SocketProbe::Live),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return match error.kind() {
                    io::ErrorKind::ConnectionRefused => Ok(SocketProbe::Stale),
                    io::ErrorKind::NotFound => Ok(SocketProbe::Absent),
                    io::ErrorKind::WouldBlock => Ok(SocketProbe::Live),
                    _ => Err(ProcessError::SocketIo {
                        path: path.display().to_string(),
                        reason: format!("connect: {error}"),
                    }),
                }
            }
        }
    }
}

/// Remove a socket path only when it is provably stale (no listener). A live
/// socket or a non-socket path is refused and left intact. Returns whether a
/// file was removed.
pub fn clear_stale_socket(path: &Path) -> Result<bool, ProcessError> {
    match probe_unix_socket(path)? {
        SocketProbe::Absent => Ok(false),
        SocketProbe::Stale => match fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(ProcessError::SocketIo {
                path: path.display().to_string(),
                reason: error.to_string(),
            }),
        },
        SocketProbe::Live => Err(ProcessError::SocketLive {
            path: path.display().to_string(),
        }),
        SocketProbe::NotSocket { .. } => Err(ProcessError::SocketNotSocket {
            path: path.display().to_string(),
        }),
    }
}
