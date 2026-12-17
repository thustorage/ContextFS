//! Phase 1 real Firecracker `fs_only` backend for the Sandbox Runtime.
//!
//! This module implements [`SandboxBackend`] over real Pando components:
//! vendored `nydusd` (virtiofs + AgentVfs control verbs) and Firecracker
//! (`fs_only` boot, API pause/resume, serial guest drain/GO). It reuses the
//! Phase 1 process foundation (`sandbox_runtime_process`) for process
//! specs, pidfd/start-time identities, synchronous reaping, stop/kill
//! escalation, short-socket helpers and the rebuildable process-state
//! cache; it introduces no per-sandbox supervisor thread, no async runtime,
//! no second store writer, and no memsnap/UFFD/Phase 2 machinery.
//!
//! All lifecycle operations are synchronous and serialized per sandbox by
//! the service's operation lock; the backend keeps only rebuildable
//! in-memory handles (one [`ProcessSupervisor`] per sandbox so different
//! sandboxes never share a blocking lock). Committed truth is always CAS:
//! checkpoints ask the mounted `AgentVfs` verb to flush+commit, rollbacks
//! move the branch ref through the nydusd `rollback` verb, and recovery
//! rebuilds [`CasTruth`] from a read-only store open (never taking
//! `writer.lock`).
//!
//! Guest control runs over Firecracker's serial stdin/stdout:
//!
//! - host → guest (serial FIFO lines): `DRAIN <seq>` and
//!   `GO <seq> - lin:inplace<seq>`;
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
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::commit::COMMIT_TAG;
use crate::hash::{hash_to_hex, hex_to_hash_strict, Hash};
use crate::object_store::ObjectStore;
use crate::pack_store::WRITER_LOCK_FILE;
use crate::sandbox_runtime::sandbox_runtime_service::{
    BackendCall, BackendCheckpointOutcome, BackendCreateOutcome, BackendRecoverOutcome,
    BackendRollbackOutcome, BackendStartOutcome, BackendStatusOutcome, BackendStopOutcome,
    SandboxBackend, SandboxPaths,
};
use crate::sandbox_runtime::{
    CaptureMode, CasTruth, CheckpointRef, CheckpointTimings, DerivedSockets, PublishedCheckpoint,
    RecoveryTimings, ResumeToken, RuntimeConfigV1, RuntimeError, MAX_UNIX_SOCKET_PATH_BYTES,
};
use crate::sandbox_runtime_process::{
    clear_stale_socket, observe_process, probe_unix_socket, process_identity, validate_socket_path,
    ProcessError, ProcessHandle, ProcessIdentity, ProcessObservation, ProcessRecord, ProcessSpec,
    ProcessStateRecord, ProcessStateStatus, ProcessStateStore, ProcessSupervisor, ReadyPolicy,
    SocketProbe, StdioSpec, StopPolicy,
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

/// Render the fs_only nydusd `ConfigV2` + `agentvfs` side-key JSON. No
/// `block`, DAX, memserve, prefetch or snapshot fields are emitted.
pub fn render_nydusd_config(config: &RuntimeConfigV1) -> Result<Value, RuntimeError> {
    config.validate().map_err(config_error)?;
    let sources = resolve_nydusd_sources(config)?;
    let entry_timeout_secs = config.nydusd.entry_timeout_ms as f64 / 1000.0;
    let attr_timeout_secs = config.nydusd.attr_timeout_ms as f64 / 1000.0;
    let mut agentvfs = serde_json::Map::new();
    agentvfs.insert("store".into(), json!(path_string(&config.store)));
    agentvfs.insert("branch".into(), json!(config.branch));
    if let Some(parent_store) = &config.parent_store {
        agentvfs.insert("parent_store".into(), json!(path_string(parent_store)));
    }
    agentvfs.insert("entry_timeout_secs".into(), json!(entry_timeout_secs));
    agentvfs.insert("attr_timeout_secs".into(), json!(attr_timeout_secs));
    if let Some(fc_api_sock) = &config.agentvfs.fc_api_sock {
        agentvfs.insert("fc_api_sock".into(), json!(path_string(fc_api_sock)));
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
    let rendered = render_nydusd_config(config)?;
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
        .stderr(StdioSpec::File(media.nydusd_stderr_log));
    if config.nydusd.request_queues != 1 {
        spec = spec
            .arg("--request-queues")
            .arg(config.nydusd.request_queues.to_string());
    }
    Ok(spec)
}

/// Build the Firecracker [`ProcessSpec`]: `firecracker --api-sock <sock>
/// --id <sandbox-id>`, working directory the sandbox directory, stdin the
/// caller-owned serial FIFO fd, stdout the guest serial log, stderr the FC
/// log.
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
    Ok(ProcessSpec::new(&fc.binary)
        .arg("--api-sock")
        .arg(&paths.firecracker_api_socket)
        .arg("--id")
        .arg(format!("agentvfs-fc-{sandbox_id}"))
        .current_dir(&config.sandbox_dir)
        .stdin(StdioSpec::Fd(fifo.as_raw_fd()))
        .stdout(StdioSpec::File(media.guest_log))
        .stderr(StdioSpec::File(media.firecracker_log)))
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
    Ok(NydusdStatus {
        branch,
        head,
        commit,
    })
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

struct GuestLogReader {
    path: PathBuf,
    offset: u64,
    pending: Vec<u8>,
}

impl GuestLogReader {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            offset: 0,
            pending: Vec::new(),
        }
    }

    fn skip_to_end(&mut self) {
        self.offset = fs::metadata(&self.path).map(|meta| meta.len()).unwrap_or(0);
        self.pending.clear();
    }

    fn poll_lines(&mut self) -> Result<Vec<String>, RuntimeError> {
        let mut file = match File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(state_io(&self.path, "open guest log", error)),
        };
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
            let mut line: Vec<u8> = self.pending.drain(..=position).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            lines.push(String::from_utf8_lossy(&line).trim().to_string());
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

fn file_contains_bytes(path: &Path, needle: &[u8]) -> bool {
    match fs::read(path) {
        Ok(bytes) => bytes.windows(needle.len()).any(|window| window == needle),
        Err(_) => false,
    }
}

struct SandboxRuntime {
    supervisor: ProcessSupervisor,
    nydusd: Option<ProcessHandle>,
    firecracker: Option<ProcessHandle>,
    fifo: Option<File>,
    guest_reader: GuestLogReader,
    started: bool,
    rollback_seq: u64,
}

impl SandboxRuntime {
    fn new(guest_log: PathBuf) -> Self {
        Self {
            supervisor: ProcessSupervisor::new(),
            nydusd: None,
            firecracker: None,
            fifo: None,
            guest_reader: GuestLogReader::new(guest_log),
            started: false,
            rollback_seq: 0,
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
            std::thread::sleep((deadline - now).min(Duration::from_millis(20)));
        }
    }

    fn go_guest(&mut self, seq: u64, timeout_ms: u64) -> Result<(), RuntimeError> {
        self.write_guest_line(
            &format!("GO {seq} - lin:inplace{seq}"),
            timeout_ms.min(5_000),
        )?;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
        loop {
            self.ensure_firecracker_alive()?;
            let lines = self.guest_reader.poll_lines()?;
            for line in lines {
                if line.contains(RBDRAIN_WATCHDOG_MARKER) {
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
            std::thread::sleep((deadline - now).min(Duration::from_millis(20)));
        }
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
                .with_socket(paths.vhost_socket.clone()),
            );
        }
        if let Some(handle) = self.firecracker {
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
                .with_socket(paths.firecracker_api_socket.clone()),
            );
        }
        let processes_running = nydusd_alive && (!self.started || firecracker_alive);
        Ok((processes_running, records))
    }
}

// ---------------------------------------------------------------------------
// Filesystem, process-state and writer.lock helpers
// ---------------------------------------------------------------------------

fn cleanup_stale_sockets_for_create(paths: &SandboxPaths) -> Result<(), RuntimeError> {
    for path in [
        &paths.vhost_socket,
        &paths.nydusd_api_socket,
        &paths.firecracker_api_socket,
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
            if !metadata.file_type().is_fifo() {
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
    for path in [
        &paths.vhost_socket,
        &paths.nydusd_api_socket,
        &paths.firecracker_api_socket,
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
    let store = ProcessStateStore::in_dir(&paths.state_dir);
    let mut record = match store.read() {
        Ok(Some(record)) => record,
        Ok(None) => {
            ProcessStateRecord::new(handle.sandbox_id.as_str()).with_generation(handle.generation)
        }
        Err(error) => return Err(RuntimeError::from(error)),
    };
    let process_record = ProcessRecord::new(role, role, ProcessStateStatus::Starting)
        .with_identity(process.identity)
        .with_socket(socket);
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
    store.write(&record).map_err(RuntimeError::from)
}

fn read_cas_truth(store_root: &Path, branch: &str) -> Result<CasTruth, RuntimeError> {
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
    let store = ObjectStore::new_pack_read_only(store_root).map_err(|error| {
        invalid(format!(
            "open store read-only {}: {error}",
            store_root.display()
        ))
    })?;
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
            if let Some(manifest) = manifest {
                if !durable_manifests.contains(&manifest) {
                    durable_manifests.push(manifest);
                }
            }
            published.push(PublishedCheckpoint {
                commit: commit_hash,
                tree: commit.tree,
                manifest,
                manifest_depth: manifest.map(|_| 0),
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
// Firecracker fs_only backend
// ---------------------------------------------------------------------------

type RuntimeKey = (String, u64);
type RuntimeCell = Arc<Mutex<SandboxRuntime>>;

/// Real Firecracker `fs_only` [`SandboxBackend`] built on the Phase 1
/// process foundation and the vendored Pando nydusd / Firecracker binaries.
#[derive(Default)]
pub struct FirecrackerBackend {
    runtimes: Mutex<BTreeMap<RuntimeKey, RuntimeCell>>,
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
}

fn validate_backend_config(config: &RuntimeConfigV1) -> Result<(), RuntimeError> {
    config.validate().map_err(config_error)?;
    if std::env::var_os("AGENTVFS_MEMSERVE_SOCK").is_some() {
        return Err(invalid(
            "AGENTVFS_MEMSERVE_SOCK must not be set for the Phase 1 fs_only backend",
        ));
    }
    if config.mem.capture != CaptureMode::FsOnly {
        return Err(RuntimeError::NotImplemented {
            feature: "live_deferred capture in the firecracker fs_only backend".into(),
        });
    }
    if config.pool.fc_warm != 0 {
        return Err(RuntimeError::NotImplemented {
            feature: "warm pool in the Phase 1 fs_only backend".into(),
        });
    }
    if config.firecracker.is_none() {
        return Err(invalid("fs_only backend requires firecracker settings"));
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
    if let Some(handle) = runtime.firecracker.take() {
        let _ = runtime
            .supervisor
            .kill(handle, config.kill_escalation.kill_grace_ms);
    }
    runtime.fifo.take();
    runtime.started = false;
    let _ = remove_fifo_file(&media.fifo);
    let _ = remove_socket_file(&paths.firecracker_api_socket);
}

fn cleanup_failed_create(
    runtime: &mut SandboxRuntime,
    config: &RuntimeConfigV1,
    paths: &SandboxPaths,
) {
    if let Some(handle) = runtime.nydusd.take() {
        let _ = runtime
            .supervisor
            .kill(handle, config.kill_escalation.kill_grace_ms);
    }
    let _ = remove_socket_file(&paths.vhost_socket);
    let _ = remove_socket_file(&paths.nydusd_api_socket);
    let _ = remove_socket_file(&paths.firecracker_api_socket);
}

impl SandboxBackend for FirecrackerBackend {
    fn create(&self, call: &BackendCall<'_>) -> Result<BackendCreateOutcome, RuntimeError> {
        let config = call.config;
        validate_backend_config(config)?;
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
        write_nydusd_config(config, &media.nydusd_config)?;
        let spec = nydusd_process_spec(config, paths)?;
        let mut runtime = SandboxRuntime::new(media.guest_log.clone());
        let handle = runtime
            .supervisor
            .spawn(&spec)
            .map_err(RuntimeError::from)?;
        runtime.nydusd = Some(handle);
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
        self.insert_runtime(call.handle, runtime);
        Ok(BackendCreateOutcome { processes })
    }

    fn start(&self, call: &BackendCall<'_>) -> Result<BackendStartOutcome, RuntimeError> {
        let config = call.config;
        validate_backend_config(config)?;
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
        let spec = match runtime.fifo.as_ref() {
            Some(fifo) => {
                firecracker_process_spec(config, paths, fifo, call.handle.sandbox_id.as_str())?
            }
            None => unreachable!("fifo just installed"),
        };
        let fc_handle = match runtime.supervisor.spawn(&spec) {
            Ok(handle) => handle,
            Err(error) => {
                cleanup_failed_start(&mut runtime, config, paths, &media);
                return Err(RuntimeError::from(error));
            }
        };
        runtime.firecracker = Some(fc_handle);
        if let Err(error) = merge_spawned_process(
            call.handle,
            paths,
            "firecracker",
            fc_handle,
            paths.firecracker_api_socket.clone(),
        ) {
            cleanup_failed_start(&mut runtime, config, paths, &media);
            return Err(error);
        }
        let ready_timeout = config.timeouts.ready_ms;
        let api_socket = paths.firecracker_api_socket.clone();
        let socket_policy =
            ReadyPolicy::new(ready_timeout, "firecracker-api-socket").with_poll_interval_ms(20);
        let socket_ready = runtime
            .supervisor
            .wait_ready_with(fc_handle, &socket_policy, |_| is_socket_file(&api_socket));
        if let Err(error) = socket_ready {
            cleanup_failed_start(&mut runtime, config, paths, &media);
            return Err(RuntimeError::from(error));
        }
        let machine = json!({
            "vcpu_count": fc.vcpu_count,
            "mem_size_mib": fc.mem_size_mib,
        });
        let mut boot = json!({
            "kernel_image_path": path_string(&fc.kernel_image),
            "boot_args": fc.boot_args_or_default(),
        });
        if let Some(initrd) = &fc.initrd {
            boot["initrd_path"] = json!(path_string(initrd));
        }
        let mut fs_body = json!({
            "fs_id": "agentvfs",
            "socket": path_string(&paths.vhost_socket),
            "tag": "agentvfs",
        });
        if config.nydusd.request_queues != 1 {
            fs_body["num_request_queues"] = json!(config.nydusd.request_queues);
        }
        let configure = (|| -> Result<(), RuntimeError> {
            fc_call(
                &paths.firecracker_api_socket,
                "PUT",
                "/machine-config",
                Some(&machine),
                ready_timeout,
                "firecracker-config",
            )?;
            fc_call(
                &paths.firecracker_api_socket,
                "PUT",
                "/boot-source",
                Some(&boot),
                ready_timeout,
                "firecracker-config",
            )?;
            fc_call(
                &paths.firecracker_api_socket,
                "PUT",
                "/fs/agentvfs",
                Some(&fs_body),
                ready_timeout,
                "firecracker-config",
            )?;
            fc_call(
                &paths.firecracker_api_socket,
                "PUT",
                "/actions",
                Some(&json!({"action_type": "InstanceStart"})),
                ready_timeout,
                "firecracker-config",
            )?;
            Ok(())
        })();
        if let Err(error) = configure {
            cleanup_failed_start(&mut runtime, config, paths, &media);
            return Err(error);
        }
        let guest_log = media.guest_log.clone();
        let guest_policy =
            ReadyPolicy::new(ready_timeout, "firecracker-guest").with_poll_interval_ms(20);
        let guest_ready = runtime
            .supervisor
            .wait_ready_with(fc_handle, &guest_policy, |_| {
                file_contains_bytes(&guest_log, GUEST_READY_MARKER.as_bytes())
            });
        if let Err(error) = guest_ready {
            cleanup_failed_start(&mut runtime, config, paths, &media);
            return Err(RuntimeError::from(error));
        }
        if let Err(error) = runtime.ensure_alive(nydusd_handle) {
            cleanup_failed_start(&mut runtime, config, paths, &media);
            return Err(error);
        }
        runtime.guest_reader = GuestLogReader::new(media.guest_log.clone());
        runtime.guest_reader.skip_to_end();
        runtime.started = true;
        let (processes_running, processes) = runtime.process_records(paths)?;
        if !processes_running {
            cleanup_failed_start(&mut runtime, config, paths, &media);
            return Err(RuntimeError::ChildExited {
                child: u64::from(fc_handle.identity.pid),
                status: 0,
            });
        }
        Ok(BackendStartOutcome { processes })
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
            &paths.firecracker_api_socket,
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
            &paths.firecracker_api_socket,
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
        let config = call.config;
        validate_backend_config(config)?;
        target.validate()?;
        if target.manifest.is_some() {
            return Err(invalid(
                "fs_only rollback target must not carry a memory manifest",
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
        let quiesce_timeout = config.timeouts.quiesce_ms;
        let total_started = Instant::now();
        runtime.rollback_seq = runtime.rollback_seq.wrapping_add(1).max(1);
        let seq = runtime.rollback_seq;
        let drain_started = Instant::now();
        runtime.drain_guest(seq, quiesce_timeout)?;
        let drain_us = elapsed_us(drain_started);
        let commit_hex = hash_to_hex(&target.commit);
        let fs_started = Instant::now();
        let rollback_result = (|| -> Result<(), RuntimeError> {
            let body = json!({
                "root": commit_hex,
                "include_delta": false,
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
            let status = fetch_nydusd_status(
                &paths.nydusd_api_socket,
                operation_timeout,
                "rollback-status",
            )?;
            if status.branch != config.branch
                || status.commit.as_deref() != Some(commit_hex.as_str())
            {
                return Err(invalid(format!(
                    "nydusd status after rollback mismatch: branch={:?} commit={:?}, expected branch={:?} commit={commit_hex}",
                    status.branch, status.commit, config.branch
                )));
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
        runtime.go_guest(seq, quiesce_timeout)?;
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

    fn recover(&self, call: &BackendCall<'_>) -> Result<BackendRecoverOutcome, RuntimeError> {
        let config = call.config;
        validate_backend_config(config)?;
        let paths = call.paths;
        let media = sandbox_media_paths(config);
        let kill_grace_ms = config.kill_escalation.kill_grace_ms;
        let mut in_memory_records: Vec<ProcessRecord> = Vec::new();
        if let Some(runtime_arc) = self.remove_runtime(call.handle) {
            let mut runtime = lock_unpoisoned(&runtime_arc);
            runtime.fifo.take();
            let mut nydusd_record = None;
            let mut fc_record = None;
            if let Some(handle) = runtime.firecracker.take() {
                let _ = runtime.supervisor.kill(handle, kill_grace_ms);
                fc_record = Some(
                    ProcessRecord::new("firecracker", "firecracker", ProcessStateStatus::Stopped)
                        .with_identity(handle.identity)
                        .with_socket(paths.firecracker_api_socket.clone()),
                );
            }
            if let Some(handle) = runtime.nydusd.take() {
                let _ = runtime.supervisor.kill(handle, kill_grace_ms);
                nydusd_record = Some(
                    ProcessRecord::new("nydusd", "nydusd", ProcessStateStatus::Stopped)
                        .with_identity(handle.identity)
                        .with_socket(paths.vhost_socket.clone()),
                );
            }
            if let Some(record) = nydusd_record {
                in_memory_records.push(record);
            }
            if let Some(record) = fc_record {
                in_memory_records.push(record);
            }
        }
        let persisted = read_persisted_processes(paths);
        cleanup_orphan_records(&persisted, None, kill_grace_ms)?;
        cleanup_sandbox_files(paths, &media)?;
        probe_store_writer_lock(&config.store)?;
        let cas = read_cas_truth(&config.store, &config.branch)?;
        let processes = if persisted.is_empty() {
            in_memory_records
        } else {
            persisted.iter().map(stopped_from_record).collect()
        };
        Ok(BackendRecoverOutcome { cas, processes })
    }
}

/// Maximum Unix socket path bytes accepted by this backend (re-exported for
/// tests asserting derived-socket bounds).
pub const FC_MAX_UNIX_SOCKET_BYTES: usize = MAX_UNIX_SOCKET_PATH_BYTES;
