//! Host-side agent-state guest control owned by the Runtime fixed worker pool.
//!
//! The Python harness supplies only replay-derived fork lengths and deadlines.
//! This module parses serial ATVERB records, invokes the ordinary Runtime
//! transaction API, releases guests, and returns receipts for Python metrics.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::sandbox_runtime::{
    CaptureMode, CheckpointRef, ForkChildTimings, OperationBody, OperationId, Receipt,
    RuntimeConfigV1, RuntimeError, RuntimeRequest, SandboxHandle, SandboxId, SandboxState,
    RUNTIME_PROTOCOL_VERSION,
};

const MAX_GUEST_LINE_BYTES: usize = 64 * 1024;
const MAX_GUEST_EVENTS: u32 = 4096;
const MAX_GUEST_TIMEOUT_MS: u64 = 24 * 60 * 60 * 1000;
const MAX_FORK_CHILDREN: u64 = 64;
const DEFAULT_FORK_LEN: u32 = 12;
const POLL_INTERVAL: Duration = Duration::from_millis(10);

fn default_done_timeout_ms() -> u64 {
    3_600_000
}

fn default_fork_timeout_ms() -> u64 {
    600_000
}

fn default_max_events() -> u32 {
    1024
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct GuestRunOptions {
    pub done_timeout_ms: u64,
    pub fork_timeout_ms: u64,
    pub max_events: u32,
    pub fork_lengths: BTreeMap<String, u32>,
    pub measure_store_bytes: bool,
}

impl Default for GuestRunOptions {
    fn default() -> Self {
        Self {
            done_timeout_ms: default_done_timeout_ms(),
            fork_timeout_ms: default_fork_timeout_ms(),
            max_events: default_max_events(),
            fork_lengths: BTreeMap::new(),
            measure_store_bytes: false,
        }
    }
}

impl GuestRunOptions {
    pub fn validate(&self) -> Result<(), RuntimeError> {
        if self.done_timeout_ms == 0 || self.done_timeout_ms > MAX_GUEST_TIMEOUT_MS {
            return Err(invalid(format!(
                "guest done_timeout_ms {} is outside 1..={MAX_GUEST_TIMEOUT_MS}",
                self.done_timeout_ms
            )));
        }
        if self.fork_timeout_ms == 0 || self.fork_timeout_ms > MAX_GUEST_TIMEOUT_MS {
            return Err(invalid(format!(
                "guest fork_timeout_ms {} is outside 1..={MAX_GUEST_TIMEOUT_MS}",
                self.fork_timeout_ms
            )));
        }
        if self.max_events == 0 || self.max_events > MAX_GUEST_EVENTS {
            return Err(invalid(format!(
                "guest max_events {} is outside 1..={MAX_GUEST_EVENTS}",
                self.max_events
            )));
        }
        for (label, len) in &self.fork_lengths {
            validate_label(label)?;
            if *len == 0 || *len > 1_000_000 {
                return Err(invalid(format!(
                    "fork length for {label:?} is outside 1..=1000000"
                )));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestVerbEvent {
    pub seq: u64,
    pub verb: String,
    pub request: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<Box<Receipt>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RuntimeError>,
    pub latency_us: u64,
    pub responded: bool,
    pub store_bytes_delta: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_bytes_total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fs_store_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_store_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<GuestChildCompletion>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestChildCompletion {
    pub handle: SandboxHandle,
    pub sandbox_dir: PathBuf,
    pub store: PathBuf,
    pub guest_log: PathBuf,
    #[serde(default)]
    pub create_us: u64,
    #[serde(default)]
    pub create_wall_us: u64,
    pub load_us: u64,
    #[serde(default)]
    pub timings: ForkChildTimings,
    pub store_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_us: Option<u64>,
    pub done: bool,
    pub stopped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestRunReceipt {
    pub sandbox: SandboxHandle,
    pub state: SandboxState,
    pub done: bool,
    pub events: Vec<GuestVerbEvent>,
    pub children: Vec<GuestChildCompletion>,
    pub log_truncations: u64,
    pub elapsed_us: u64,
}

pub trait GuestControlPlane: Sync {
    fn guest_invoke(&self, request: RuntimeRequest) -> Result<Receipt, RuntimeError>;
}

fn invalid(reason: impl Into<String>) -> RuntimeError {
    RuntimeError::InvalidRequest {
        reason: reason.into(),
    }
}

fn guest_io(path: &Path, action: &str, error: impl std::fmt::Display) -> RuntimeError {
    RuntimeError::GuestQuiesceFailed {
        detail: format!("{} {}: {error}", path.display(), action),
    }
}

fn elapsed_us(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_micros())
        .unwrap_or(u64::MAX)
        .max(1)
}

fn directory_bytes(path: &Path) -> u64 {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return 0;
    };
    if metadata.is_file() {
        return metadata.len();
    }
    if !metadata.is_dir() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| directory_bytes(&entry.path()))
        .sum()
}

fn validate_label(label: &str) -> Result<(), RuntimeError> {
    if label.is_empty()
        || label.len() > 48
        || !label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return Err(invalid(format!(
            "guest label {label:?} must be 1..=48 ASCII alphanumeric, '.', '_' or '-' bytes"
        )));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct GuestVerb {
    seq: u64,
    verb: String,
    payload: Value,
}

fn parse_atverb(line: &str) -> Result<Option<GuestVerb>, RuntimeError> {
    let trimmed = line.trim();
    if !trimmed.starts_with("ATVERB ") {
        return Ok(None);
    }
    let mut fields = trimmed.splitn(4, char::is_whitespace);
    let _marker = fields.next();
    let seq = fields
        .next()
        .ok_or_else(|| invalid("ATVERB is missing seq"))?
        .parse::<u64>()
        .map_err(|error| invalid(format!("ATVERB has invalid seq: {error}")))?;
    if seq == 0 {
        return Err(invalid("ATVERB seq must be non-zero"));
    }
    let verb = fields
        .next()
        .ok_or_else(|| invalid("ATVERB is missing verb"))?
        .to_string();
    let payload: Value = serde_json::from_str(fields.next().unwrap_or("{}"))
        .map_err(|error| invalid(format!("ATVERB has invalid JSON payload: {error}")))?;
    let object = payload
        .as_object()
        .ok_or_else(|| invalid("ATVERB payload must be a JSON object"))?;
    if object.get("seq").and_then(Value::as_u64) != Some(seq)
        || object.get("verb").and_then(Value::as_str) != Some(verb.as_str())
    {
        return Err(invalid("ATVERB envelope and payload seq/verb disagree"));
    }
    Ok(Some(GuestVerb { seq, verb, payload }))
}

struct GuestLogCursor {
    path: PathBuf,
    offset: u64,
    pending: Vec<u8>,
    truncations: u64,
}

impl GuestLogCursor {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            offset: 0,
            pending: Vec::new(),
            truncations: 0,
        }
    }

    fn restored(&mut self) {
        self.offset = 0;
        self.pending.clear();
        self.truncations += 1;
    }

    fn poll(&mut self) -> Result<Vec<String>, RuntimeError> {
        let mut file = match File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(guest_io(&self.path, "open", error)),
        };
        let length = file
            .metadata()
            .map_err(|error| guest_io(&self.path, "stat", error))?
            .len();
        if length < self.offset {
            self.restored();
        }
        if length == self.offset {
            return Ok(Vec::new());
        }
        file.seek(SeekFrom::Start(self.offset))
            .map_err(|error| guest_io(&self.path, "seek", error))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|error| guest_io(&self.path, "read", error))?;
        self.offset += bytes.len() as u64;
        self.pending.extend_from_slice(&bytes);
        if self.pending.len() > MAX_GUEST_LINE_BYTES && !self.pending.contains(&b'\n') {
            return Err(invalid(format!(
                "guest log partial line exceeds {MAX_GUEST_LINE_BYTES} bytes"
            )));
        }
        let mut lines = Vec::new();
        while let Some(position) = self.pending.iter().position(|byte| *byte == b'\n') {
            if position > MAX_GUEST_LINE_BYTES {
                return Err(invalid(format!(
                    "guest log line exceeds {MAX_GUEST_LINE_BYTES} bytes"
                )));
            }
            let mut line: Vec<u8> = self.pending.drain(..=position).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            lines.push(String::from_utf8_lossy(&line).into_owned());
        }
        Ok(lines)
    }
}

fn write_guest_line(path: &Path, line: &str, timeout: Duration) -> Result<(), RuntimeError> {
    let deadline = Instant::now() + timeout;
    let mut payload = line.as_bytes().to_vec();
    payload.push(b'\n');
    let mut file = loop {
        match OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => break file,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if Instant::now() < deadline => {
                let _ = error;
                std::thread::sleep(POLL_INTERVAL);
            }
            Err(error) => return Err(guest_io(path, "open for guest response", error)),
        }
    };
    let mut written = 0usize;
    while written < payload.len() {
        match file.write(&payload[written..]) {
            Ok(0) => return Err(guest_io(path, "write returned zero", "closed")),
            Ok(count) => written += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(guest_io(path, "write timed out", "would block"));
                }
                std::thread::sleep(POLL_INTERVAL);
            }
            Err(error) => return Err(guest_io(path, "write guest response", error)),
        }
    }
    Ok(())
}

#[derive(Clone)]
struct CheckpointBinding {
    reference: CheckpointRef,
    seq: u64,
}

struct GuestRunner<'a> {
    control: &'a dyn GuestControlPlane,
    handle: SandboxHandle,
    config: RuntimeConfigV1,
    options: GuestRunOptions,
    shutdown: Arc<AtomicBool>,
    operation_prefix: String,
    cursor: GuestLogCursor,
    checkpoints: BTreeMap<String, CheckpointBinding>,
    last_checkpoint: Option<String>,
    events: Vec<GuestVerbEvent>,
    children: Vec<GuestChildCompletion>,
    restore_count: u64,
    last_seq: Option<u64>,
}

struct DispatchOutcome {
    event: GuestVerbEvent,
    continue_run: bool,
    restored: bool,
}

impl<'a> GuestRunner<'a> {
    fn request(&self, handle: SandboxHandle, suffix: &str, body: OperationBody) -> RuntimeRequest {
        RuntimeRequest {
            protocol_version: RUNTIME_PROTOCOL_VERSION,
            op_id: OperationId::new(format!("{}-{suffix}", self.operation_prefix))
                .expect("bounded guest operation id"),
            sandbox: handle,
            body,
        }
    }

    fn invoke(
        &self,
        handle: SandboxHandle,
        suffix: &str,
        body: OperationBody,
    ) -> Result<Receipt, RuntimeError> {
        self.control
            .guest_invoke(self.request(handle, suffix, body))
    }

    fn response_path(&self) -> PathBuf {
        self.config.sandbox_dir.join("fifo")
    }

    fn event(
        &self,
        verb: &GuestVerb,
        started: Instant,
        receipt: Option<Receipt>,
        error: Option<RuntimeError>,
        responded: bool,
    ) -> GuestVerbEvent {
        GuestVerbEvent {
            seq: verb.seq,
            verb: verb.verb.clone(),
            request: verb.payload.clone(),
            receipt: receipt.map(Box::new),
            error,
            latency_us: elapsed_us(started),
            responded,
            store_bytes_delta: 0,
            store_bytes_total: None,
            fs_store_bytes: None,
            mem_store_bytes: None,
            children: Vec::new(),
        }
    }

    fn dispatch(&mut self, verb: GuestVerb) -> DispatchOutcome {
        if self.shutdown.load(Ordering::SeqCst) {
            return DispatchOutcome {
                event: self.event(
                    &verb,
                    Instant::now(),
                    None,
                    Some(RuntimeError::GuestQuiesceFailed {
                        detail: "guest_run cancelled before dispatch".into(),
                    }),
                    false,
                ),
                continue_run: false,
                restored: false,
            };
        }
        let before = self
            .options
            .measure_store_bytes
            .then(|| directory_bytes(&self.config.store));
        let mut outcome = self.dispatch_inner(verb);
        if let Some(before) = before {
            let after = directory_bytes(&self.config.store);
            outcome.event.store_bytes_delta = after.saturating_sub(before);
            outcome.event.store_bytes_total = Some(after);
            outcome.event.fs_store_bytes =
                Some(directory_bytes(&self.config.store.join("data.pack")));
            outcome.event.mem_store_bytes =
                Some(directory_bytes(&self.config.store.join("mem.pack")));
        }
        outcome
    }

    fn dispatch_inner(&mut self, verb: GuestVerb) -> DispatchOutcome {
        let started = Instant::now();
        if let Some(last) = self.last_seq {
            if verb.seq <= last {
                let error = invalid(format!(
                    "guest seq {} does not advance beyond {last} in one log generation",
                    verb.seq
                ));
                return DispatchOutcome {
                    event: self.event(&verb, started, None, Some(error), false),
                    continue_run: false,
                    restored: false,
                };
            }
        }
        self.last_seq = Some(verb.seq);
        match verb.verb.as_str() {
            "checkpoint" => self.checkpoint(verb, started),
            "rollback" => self.rollback(verb, started),
            "fork" => self.fork(verb, started),
            _ => {
                let error = invalid(format!("unknown guest verb {:?}", verb.verb));
                let response = write_guest_line(
                    &self.response_path(),
                    &format!("GO {} -", verb.seq),
                    Duration::from_millis(self.config.timeouts.quiesce_ms),
                );
                let responded = response.is_ok();
                let error = match response {
                    Ok(()) => Some(error),
                    Err(response_error) => Some(response_error),
                };
                DispatchOutcome {
                    event: self.event(&verb, started, None, error, responded),
                    continue_run: responded,
                    restored: false,
                }
            }
        }
    }

    fn reject_without_transaction(
        &self,
        verb: &GuestVerb,
        started: Instant,
        error: RuntimeError,
    ) -> DispatchOutcome {
        let response = write_guest_line(
            &self.response_path(),
            &format!("GO {} -", verb.seq),
            Duration::from_millis(self.config.timeouts.quiesce_ms),
        );
        let responded = response.is_ok();
        let error = match response {
            Ok(()) => Some(error),
            Err(response_error) => Some(response_error),
        };
        DispatchOutcome {
            event: self.event(verb, started, None, error, responded),
            continue_run: responded,
            restored: false,
        }
    }

    fn checkpoint(&mut self, verb: GuestVerb, started: Instant) -> DispatchOutcome {
        let label = match verb.payload.get("label").and_then(Value::as_str) {
            Some(label) => match validate_label(label) {
                Ok(()) => label.to_string(),
                Err(error) => return self.reject_without_transaction(&verb, started, error),
            },
            None => {
                return self.reject_without_transaction(
                    &verb,
                    started,
                    invalid("checkpoint label is missing"),
                )
            }
        };
        let suffix = format!("ckpt-{}", verb.seq);
        let result = self.invoke(self.handle.clone(), &suffix, OperationBody::Checkpoint);
        let receipt = match result {
            Ok(Receipt::Checkpoint(receipt)) => receipt,
            Ok(other) => {
                return DispatchOutcome {
                    event: self.event(
                        &verb,
                        started,
                        Some(other),
                        Some(invalid("checkpoint returned a non-checkpoint receipt")),
                        false,
                    ),
                    continue_run: false,
                    restored: false,
                }
            }
            Err(error) => {
                return DispatchOutcome {
                    event: self.event(&verb, started, None, Some(error), false),
                    continue_run: false,
                    restored: false,
                }
            }
        };
        let Some(commit) = receipt.commit else {
            return DispatchOutcome {
                event: self.event(
                    &verb,
                    started,
                    Some(Receipt::Checkpoint(receipt)),
                    Some(invalid("published checkpoint has no commit")),
                    false,
                ),
                continue_run: false,
                restored: false,
            };
        };
        let binding = CheckpointBinding {
            reference: CheckpointRef {
                commit,
                manifest: receipt.manifest,
                generation: self.handle.generation,
            },
            seq: verb.seq,
        };
        self.checkpoints.insert(label.clone(), binding);
        self.last_checkpoint = Some(label);
        let response = write_guest_line(
            &self.response_path(),
            &format!("GO {} -", verb.seq),
            Duration::from_millis(self.config.timeouts.quiesce_ms),
        );
        let responded = response.is_ok();
        DispatchOutcome {
            event: self.event(
                &verb,
                started,
                Some(Receipt::Checkpoint(receipt)),
                response.err(),
                responded,
            ),
            continue_run: responded,
            restored: false,
        }
    }

    fn rollback(&mut self, verb: GuestVerb, started: Instant) -> DispatchOutcome {
        let binding = match verb
            .payload
            .get("label")
            .and_then(Value::as_str)
            .and_then(|label| self.checkpoints.get(label))
            .cloned()
        {
            Some(binding) => binding,
            None => {
                let response = write_guest_line(
                    &self.response_path(),
                    &format!("GO {} -", verb.seq),
                    Duration::from_millis(self.config.timeouts.quiesce_ms),
                );
                let responded = response.is_ok();
                return DispatchOutcome {
                    event: self.event(
                        &verb,
                        started,
                        None,
                        Some(invalid("rollback target has no Runtime checkpoint")),
                        responded,
                    ),
                    continue_run: responded,
                    restored: false,
                };
            }
        };
        let resume_step = verb.payload.get("resume_step").and_then(Value::as_u64);
        let fs_only = self.config.mem.capture == CaptureMode::FsOnly;
        let body = if fs_only {
            OperationBody::GuestRollback {
                target: binding.reference.clone(),
                seq: verb.seq,
                resume_step,
            }
        } else {
            OperationBody::Restore {
                target: binding.reference.clone(),
            }
        };
        if !fs_only {
            let archive = self
                .config
                .sandbox_dir
                .join(format!("guest-restore{}-pre.log", self.restore_count + 1));
            if let Err(error) = fs::copy(&self.cursor.path, &archive) {
                return DispatchOutcome {
                    event: self.event(
                        &verb,
                        started,
                        None,
                        Some(guest_io(&archive, "archive pre-restore guest log", error)),
                        false,
                    ),
                    continue_run: false,
                    restored: false,
                };
            }
        }
        let suffix = format!("rollback-{}", verb.seq);
        let result = self.invoke(self.handle.clone(), &suffix, body);
        let receipt = match result {
            Ok(receipt @ Receipt::Rollback(_)) if fs_only => receipt,
            Ok(receipt @ Receipt::Restore(_)) if !fs_only => receipt,
            Ok(other) => {
                return DispatchOutcome {
                    event: self.event(
                        &verb,
                        started,
                        Some(other),
                        Some(invalid("rollback returned the wrong receipt kind")),
                        false,
                    ),
                    continue_run: false,
                    restored: false,
                }
            }
            Err(error) => {
                return DispatchOutcome {
                    event: self.event(&verb, started, None, Some(error), false),
                    continue_run: false,
                    restored: false,
                }
            }
        };
        if fs_only {
            return DispatchOutcome {
                event: self.event(&verb, started, Some(receipt), None, true),
                continue_run: true,
                restored: false,
            };
        }
        self.restore_count += 1;
        let resume = resume_step
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let response = write_guest_line(
            &self.response_path(),
            &format!(
                "GO {} {resume} lin:restore{}",
                binding.seq, self.restore_count
            ),
            Duration::from_millis(self.config.timeouts.quiesce_ms),
        );
        let responded = response.is_ok();
        DispatchOutcome {
            event: self.event(&verb, started, Some(receipt), response.err(), responded),
            continue_run: responded,
            restored: true,
        }
    }

    fn child_config(&self, label: &str, index: u64) -> Result<RuntimeConfigV1, RuntimeError> {
        let base = self
            .config
            .sandbox_dir
            .parent()
            .unwrap_or(self.config.sandbox_dir.as_path())
            .join(format!("{label}-c{index}"));
        let mut config = self.config.clone();
        config.sandbox_dir = base.join("sb");
        config.store = base.join("store");
        config.parent_store = Some(self.config.store.clone());
        config.socket_dir = self.config.socket_dir.join(format!("{label}-c{index}"));
        if let Some(cache) = config.nydusd.cache_dir.as_mut() {
            *cache = base.join("cache");
        }
        Ok(config)
    }

    fn stop_created_child(&self, handle: SandboxHandle, suffix: &str) {
        if let Err(stop_error) = self.invoke(
            handle.clone(),
            &format!("{suffix}-stop"),
            OperationBody::Stop,
        ) {
            if let Err(kill_error) = self.invoke(handle, &format!("{suffix}-kill"), OperationBody::Kill)
            {
                eprintln!(
                    "agentvfs: execution create abort cleanup failed: stop={stop_error}; kill={kill_error}"
                );
            }
        }
    }

    fn stop_child(&mut self, child_index: usize, seq: u64, child_number: u64) {
        if self.children[child_index].stopped {
            return;
        }
        let suffix = format!("fork-stop-{seq}-{child_number}");
        let handle = self.children[child_index].handle.clone();
        match self.invoke(handle.clone(), &suffix, OperationBody::Stop) {
            Ok(_) => self.children[child_index].stopped = true,
            Err(stop_error) => {
                let kill_suffix = format!("fork-kill-{seq}-{child_number}");
                match self.invoke(handle, &kill_suffix, OperationBody::Kill) {
                    Ok(_) => self.children[child_index].stopped = true,
                    Err(kill_error) => {
                        self.children[child_index].stop_error =
                            Some(format!("stop={stop_error:?}; kill={kill_error:?}"));
                    }
                }
            }
        }
    }

    fn fork(&mut self, verb: GuestVerb, started: Instant) -> DispatchOutcome {
        let child_start = self.children.len();
        let result = self.fork_inner(&verb, started);
        let (receipt, error) = match result {
            Ok(receipt) => (Some(receipt), None),
            Err(error) => (None, Some(error)),
        };
        if error.is_some() {
            for offset in 0..self.children.len().saturating_sub(child_start) {
                self.stop_child(child_start + offset, verb.seq, (offset + 1) as u64);
            }
        }
        for child in &mut self.children[child_start..] {
            child.store_bytes = directory_bytes(&child.store);
        }
        let children = self.children[child_start..].to_vec();
        let response = write_guest_line(
            &self.response_path(),
            &format!("GO {} -", verb.seq),
            Duration::from_millis(self.config.timeouts.quiesce_ms),
        );
        let responded = response.is_ok();
        let error = match response {
            Ok(()) => error,
            Err(response_error) => Some(response_error),
        };
        let mut event = self.event(&verb, started, receipt, error, responded);
        event.children = children;
        DispatchOutcome {
            event,
            continue_run: responded,
            restored: false,
        }
    }

    fn fork_inner(&mut self, verb: &GuestVerb, started: Instant) -> Result<Receipt, RuntimeError> {
        let label = verb
            .payload
            .get("label")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("fork label is missing"))?;
        validate_label(label)?;
        let child_count = verb
            .payload
            .get("n")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid("fork child count is missing"))?;
        if child_count == 0 || child_count > MAX_FORK_CHILDREN {
            return Err(invalid(format!(
                "fork child count {child_count} is outside 1..={MAX_FORK_CHILDREN}"
            )));
        }
        let pc = verb
            .payload
            .get("pc")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid("fork pc is missing"))?;
        let resume_step = pc
            .checked_add(1)
            .ok_or_else(|| invalid("fork pc overflows u64"))?;
        let parent_label = self
            .last_checkpoint
            .clone()
            .ok_or_else(|| invalid("fork requires a landed Runtime checkpoint"))?;
        let binding = self.checkpoints[&parent_label].clone();
        let fork_len = self
            .options
            .fork_lengths
            .get(label)
            .copied()
            .unwrap_or(DEFAULT_FORK_LEN);
        let create_batch_started = Instant::now();
        let mut specs = Vec::new();
        for index in 1..=child_count {
            let id = SandboxId::new(format!(
                "{}-{label}-c{index}",
                self.handle.sandbox_id.as_str()
            ))
            .map_err(|error| invalid(format!("fork child id: {error:?}")))?;
            let handle = SandboxHandle {
                sandbox_id: id,
                generation: 1,
            };
            let mut config = self.child_config(label, index)?;
            config.execution_seed = Some(binding.reference.clone());
            specs.push((handle, config, index));
        }
        let runner = &*self;
        let create_results = std::thread::scope(|scope| {
            let mut workers = Vec::new();
            for (handle, config, index) in &specs {
                workers.push(scope.spawn(move || {
                    let started = Instant::now();
                    let result = runner.invoke(
                        handle.clone(),
                        &format!("fork-create-{}-{index}", verb.seq),
                        OperationBody::Create {
                            config: Box::new(config.clone()),
                        },
                    );
                    (elapsed_us(started), result)
                }));
            }
            workers
                .into_iter()
                .map(|worker| worker.join().expect("execution create worker panicked"))
                .collect::<Vec<_>>()
        });
        let create_wall_us = elapsed_us(create_batch_started).max(1);
        let mut configs = Vec::new();
        let mut handles = Vec::new();
        let mut create_timings = Vec::new();
        let mut created = Vec::new();
        let mut first_error = None;
        for ((handle, config, _), (call_us, result)) in
            specs.into_iter().zip(create_results.into_iter())
        {
            match result {
                Ok(_) => {
                    created.push(handle.clone());
                    create_timings.push(call_us);
                    configs.push(config);
                    handles.push(handle);
                }
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }
        if let Some(error) = first_error {
            for handle in created {
                self.stop_created_child(handle, "fork-create-abort");
            }
            return Err(error);
        }
        let receipt = match self.invoke(
            self.handle.clone(),
            &format!("fork-{}", verb.seq),
            OperationBody::Fork {
                parent: binding.reference.clone(),
                children: handles.clone(),
            },
        ) {
            Ok(Receipt::Fork(receipt)) => receipt,
            Ok(_) => {
                for handle in &handles {
                    self.stop_created_child(handle.clone(), "fork-request-abort");
                }
                return Err(invalid("fork returned a non-fork receipt"));
            }
            Err(error) => {
                for handle in &handles {
                    self.stop_created_child(handle.clone(), "fork-request-abort");
                }
                return Err(error);
            }
        };
        let mut loaded = Vec::new();
        for (position, result) in receipt.children.iter().enumerate() {
            let config = configs[position].clone();
            let loaded_outcome = matches!(
                &result.outcome,
                crate::sandbox_runtime::ChildForkOutcome::Loaded { .. }
            );
            let child = GuestChildCompletion {
                handle: result.handle.clone(),
                sandbox_dir: config.sandbox_dir.clone(),
                store: config.store.clone(),
                guest_log: config.sandbox_dir.join("guest.log"),
                create_us: create_timings[position],
                create_wall_us,
                load_us: result.load_us,
                timings: result.timings.clone(),
                store_bytes: directory_bytes(&config.store),
                done_us: None,
                done: false,
                stopped: false,
                stop_error: None,
            };
            let child_index = self.children.len();
            self.children.push(child);
            if loaded_outcome {
                write_guest_line(
                    &config.sandbox_dir.join("fifo"),
                    &format!("GO {} {resume_step} fork:{fork_len}", binding.seq),
                    Duration::from_millis(self.config.timeouts.quiesce_ms),
                )?;
            }
            if loaded_outcome {
                loaded.push((child_index, config));
            }
        }
        let deadline = Instant::now() + Duration::from_millis(self.options.fork_timeout_ms);
        let mut pending: BTreeSet<usize> = loaded.iter().map(|(position, _)| *position).collect();
        while !pending.is_empty()
            && Instant::now() < deadline
            && !self.shutdown.load(Ordering::SeqCst)
        {
            for (position, config) in &loaded {
                if !pending.contains(position) {
                    continue;
                }
                let text =
                    fs::read_to_string(config.sandbox_dir.join("guest.log")).unwrap_or_default();
                if text.lines().any(|line| {
                    let line = line.trim();
                    line == "CHILD_DONE" || line.starts_with("ASRUN_DONE")
                }) {
                    pending.remove(position);
                    self.children[*position].done = true;
                    self.children[*position].done_us = Some(elapsed_us(started));
                }
            }
            if !pending.is_empty() {
                std::thread::sleep(POLL_INTERVAL);
            }
        }
        let child_start = self.children.len() - receipt.children.len();
        for offset in 0..receipt.children.len() {
            let index = child_start + offset;
            let seq = verb.seq;
            self.stop_child(index, seq, (offset + 1) as u64);
        }
        if !pending.is_empty()
            || self.children[child_start..]
                .iter()
                .any(|child| !child.done || !child.stopped || child.stop_error.is_some())
        {
            return Err(RuntimeError::GuestQuiesceFailed {
                detail: format!("fork children did not all complete and stop cleanly: {pending:?}"),
            });
        }
        Ok(Receipt::Fork(receipt))
    }

    fn run(mut self) -> Result<GuestRunReceipt, RuntimeError> {
        let started = Instant::now();
        let deadline = started + Duration::from_millis(self.options.done_timeout_ms);
        let mut done = false;
        'outer: while Instant::now() < deadline && !self.shutdown.load(Ordering::SeqCst) {
            for line in self.cursor.poll()? {
                if self.shutdown.load(Ordering::SeqCst) {
                    break 'outer;
                }
                if line.trim().starts_with("ASRUN_DONE") {
                    done = true;
                    break 'outer;
                }
                let Some(verb) = parse_atverb(&line)? else {
                    continue;
                };
                if self.events.len() >= self.options.max_events as usize {
                    return Err(invalid("guest event budget exhausted"));
                }
                let outcome = self.dispatch(verb);
                let continue_run = outcome.continue_run;
                let restored = outcome.restored;
                self.events.push(outcome.event);
                if restored {
                    self.cursor.restored();
                    self.last_seq = None;
                    continue 'outer;
                }
                if !continue_run {
                    break 'outer;
                }
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        if !done
            && !self.shutdown.load(Ordering::SeqCst)
            && self.events.last().is_some_and(|event| event.responded)
        {
            return Err(RuntimeError::Timeout {
                phase: "guest ASRUN_DONE".into(),
                timeout_ms: self.options.done_timeout_ms,
            });
        }
        let state = if self.shutdown.load(Ordering::SeqCst) {
            SandboxState::Stopped
        } else if done {
            SandboxState::Running
        } else {
            SandboxState::Failed
        };
        Ok(GuestRunReceipt {
            sandbox: self.handle,
            state,
            done,
            events: self.events,
            children: self.children,
            log_truncations: self.cursor.truncations,
            elapsed_us: elapsed_us(started),
        })
    }
}

pub fn run_guest(
    control: &dyn GuestControlPlane,
    request: &RuntimeRequest,
    config: RuntimeConfigV1,
    options: GuestRunOptions,
    shutdown: Arc<AtomicBool>,
) -> Result<GuestRunReceipt, RuntimeError> {
    options.validate()?;
    let operation_prefix = format!("{}-g", request.op_id.as_str());
    if operation_prefix.len() + 32 > crate::sandbox_runtime::MAX_OPERATION_ID_BYTES {
        return Err(invalid("guest operation id prefix is too long"));
    }
    let cursor = GuestLogCursor::new(config.sandbox_dir.join("guest.log"));
    GuestRunner {
        control,
        handle: request.sandbox.clone(),
        config,
        options,
        shutdown,
        operation_prefix,
        cursor,
        checkpoints: BTreeMap::new(),
        last_checkpoint: None,
        events: Vec::new(),
        children: Vec::new(),
        restore_count: 0,
        last_seq: None,
    }
    .run()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atverb_requires_matching_envelope_and_payload() {
        let verb = parse_atverb(
            "ATVERB 7 checkpoint {\"seq\":7,\"verb\":\"checkpoint\",\"label\":\"c1\"}",
        )
        .unwrap()
        .unwrap();
        assert_eq!(verb.seq, 7);
        assert_eq!(verb.verb, "checkpoint");
        assert!(parse_atverb("ATVERB 7 checkpoint {\"seq\":8,\"verb\":\"checkpoint\"}").is_err());
        assert!(parse_atverb("ordinary serial output").unwrap().is_none());
    }

    #[test]
    fn options_bound_work_and_fanout() {
        let mut options = GuestRunOptions::default();
        options.fork_lengths.insert("f1".into(), 8);
        options.validate().unwrap();
        options.max_events = 0;
        assert!(options.validate().is_err());
        options.max_events = 8;
        options.fork_lengths.insert("../escape".into(), 8);
        assert!(options.validate().is_err());
    }
}
