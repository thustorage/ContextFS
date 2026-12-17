use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use agentvfs::hash::{hex_to_hash_strict, Hash};
use agentvfs::sandbox_runtime::sandbox_runtime_fc::{
    derive_sandbox_paths, sandbox_media_paths, SandboxMediaPaths,
};
use agentvfs::sandbox_runtime::sandbox_runtime_service::SandboxPaths;
use agentvfs::sandbox_runtime::{
    parse_v1_config_value, CheckpointReceipt, LifecycleReceipt, OperationBody, OperationId,
    Receipt, RecoveryReport, RollbackReceipt, RuntimeConfigV1, RuntimeError, RuntimeRequest,
    RuntimeResponse, SandboxHandle, SandboxId, StatusReceipt, RUNTIME_PROTOCOL_VERSION,
};
use agentvfs::sandbox_runtime_process::{
    observe_process, ProcessObservation, ProcessRecord, ProcessStateStore,
};
use serde_json::{json, Value};

/// All test artifacts live under the mandated Phase 1 fc1 evidence root.
pub const DEFAULT_TEST_ROOT: &str = "/mnt/disk/pando-sandbox-runtime-phase1/fc1";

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
    match std::env::var_os("AGENTVFS_FC_TEST_ROOT") {
        Some(root) => PathBuf::from(root),
        None => PathBuf::from(DEFAULT_TEST_ROOT),
    }
}

pub struct TestDir {
    path: PathBuf,
    keep: bool,
}

impl TestDir {
    pub fn new(name: &str) -> Self {
        let base = test_root().join("w");
        fs::create_dir_all(&base).expect("create test work root");
        let counter = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = base.join(format!("{name}-{:x}-{counter}", std::process::id()));
        if path.exists() {
            let _ = fs::remove_dir_all(&path);
        }
        fs::create_dir_all(&path).expect("create test dir");
        Self { path, keep: false }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    pub fn write_file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(&path, bytes).expect("write test file");
        path
    }

    pub fn write_script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.join(name);
        fs::write(&path, body).expect("write test script");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod test script");
        path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if self.keep {
            eprintln!("keeping evidence dir: {}", self.path.display());
            return;
        }
        if std::thread::panicking() {
            eprintln!("keeping failed test dir: {}", self.path.display());
            return;
        }
        if let Err(error) = fs::remove_dir_all(&self.path) {
            eprintln!("failed to remove test dir {}: {error}", self.path.display());
        }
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

pub fn parse_hash_hex(hex: &str) -> Hash {
    hex_to_hash_strict(hex).unwrap_or_else(|| panic!("not a hash: {hex:?}"))
}

pub fn hex_bytes(byte: u8) -> String {
    format!("{byte:02x}").repeat(32)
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
        RuntimeResponse::Ok { receipt, .. } => panic!("expected error response, got {receipt:?}"),
        RuntimeResponse::Error { error, .. } => error,
    }
}

pub fn expect_lifecycle(receipt: Receipt) -> LifecycleReceipt {
    match receipt {
        Receipt::Lifecycle(receipt) => receipt,
        other => panic!("expected lifecycle receipt, got {other:?}"),
    }
}

pub fn expect_status(receipt: Receipt) -> StatusReceipt {
    match receipt {
        Receipt::Status(receipt) => receipt,
        other => panic!("expected status receipt, got {other:?}"),
    }
}

pub fn expect_checkpoint(receipt: Receipt) -> CheckpointReceipt {
    match receipt {
        Receipt::Checkpoint(receipt) => receipt,
        other => panic!("expected checkpoint receipt, got {other:?}"),
    }
}

pub fn expect_rollback(receipt: Receipt) -> RollbackReceipt {
    match receipt {
        Receipt::Rollback(receipt) => receipt,
        other => panic!("expected rollback receipt, got {other:?}"),
    }
}

pub fn expect_recovery(receipt: Receipt) -> RecoveryReport {
    match receipt {
        Receipt::Recovery(report) => report,
        other => panic!("expected recovery receipt, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Config helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Timeouts {
    pub ready_ms: u64,
    pub quiesce_ms: u64,
    pub operation_ms: u64,
    pub term_grace_ms: u64,
    pub kill_grace_ms: u64,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            ready_ms: 30_000,
            quiesce_ms: 45_000,
            operation_ms: 600_000,
            term_grace_ms: 5_000,
            kill_grace_ms: 5_000,
        }
    }
}

impl Timeouts {
    pub fn mock() -> Self {
        Self {
            ready_ms: 5_000,
            quiesce_ms: 5_000,
            operation_ms: 5_000,
            term_grace_ms: 1_500,
            kill_grace_ms: 1_500,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ConfigPaths {
    pub sandbox_dir: PathBuf,
    pub socket_dir: PathBuf,
    pub store: PathBuf,
    pub bootstrap: PathBuf,
    pub blobs_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub branch: String,
}

pub struct FirecrackerConfigPaths<'a> {
    pub binary: &'a Path,
    pub kernel_image: &'a Path,
    pub initrd: Option<&'a Path>,
}

pub fn config_json(
    paths: &ConfigPaths,
    nydusd_binary: &Path,
    firecracker: Option<FirecrackerConfigPaths<'_>>,
    timeouts: &Timeouts,
) -> Value {
    let mut value = json!({
        "sandbox_dir": paths.sandbox_dir.to_string_lossy(),
        "store": paths.store.to_string_lossy(),
        "branch": paths.branch,
        "bootstrap": paths.bootstrap.to_string_lossy(),
        "nydusd": {
            "binary": nydusd_binary.to_string_lossy(),
            "request_queues": 1,
            "entry_timeout_ms": 1000,
            "attr_timeout_ms": 1000,
            "blobs_dir": paths.blobs_dir.to_string_lossy(),
            "cache_dir": paths.cache_dir.to_string_lossy(),
        },
        "vmm": "firecracker",
        "mem": {"capture": "fs_only"},
        "socket_dir": paths.socket_dir.to_string_lossy(),
        "timeouts": {
            "ready_ms": timeouts.ready_ms,
            "quiesce_ms": timeouts.quiesce_ms,
            "land_ms": 120_000,
            "operation_ms": timeouts.operation_ms,
        },
        "kill_escalation": {
            "term_grace_ms": timeouts.term_grace_ms,
            "kill_grace_ms": timeouts.kill_grace_ms,
        },
    });
    if let Some(fc) = firecracker {
        let mut fc_value = json!({
            "binary": fc.binary.to_string_lossy(),
            "kernel_image": fc.kernel_image.to_string_lossy(),
            "vcpu_count": 1,
            "mem_size_mib": 512,
        });
        if let Some(initrd) = fc.initrd {
            fc_value["initrd"] = json!(initrd.to_string_lossy());
        }
        value["firecracker"] = fc_value;
    }
    value
}

pub fn parse_config(value: Value) -> RuntimeConfigV1 {
    parse_v1_config_value(value).expect("test config validates")
}

pub struct MockSandboxFixture {
    pub config: RuntimeConfigV1,
    pub media: SandboxMediaPaths,
    pub state_dir: PathBuf,
}

pub fn prepare_mock_sandbox(dir: &TestDir, timeouts: &Timeouts) -> MockSandboxFixture {
    prepare_mock_sandbox_mode(dir, timeouts, false)
}

pub fn prepare_mock_live_sandbox(dir: &TestDir, timeouts: &Timeouts) -> MockSandboxFixture {
    prepare_mock_sandbox_mode(dir, timeouts, true)
}

fn prepare_mock_sandbox_mode(
    dir: &TestDir,
    timeouts: &Timeouts,
    live: bool,
) -> MockSandboxFixture {
    let bootstrap = dir.write_file("boot.rafs", b"mock-rafs");
    let blobs_dir = dir.join("blobs");
    fs::create_dir_all(&blobs_dir).expect("create blobs dir");
    let kernel = dir.write_file("vmlinux", b"mock-kernel");
    let initrd = dir.write_file("initrd.cpio.gz", b"mock-initrd");
    let cache_dir = dir.join("cache");
    fs::create_dir_all(&cache_dir).expect("create cache dir");
    let nydusd_binary = dir.write_script("mock-nydusd", "#!/bin/sh\nexec sleep 600\n");
    let fc_binary = dir.write_script("mock-fc", include_str!("fixtures/mock_fc.py"));
    let paths = ConfigPaths {
        sandbox_dir: dir.join("sb"),
        socket_dir: dir.join("s"),
        store: dir.join("store"),
        bootstrap,
        blobs_dir,
        cache_dir,
        branch: "main".into(),
    };
    let mut value = config_json(
        &paths,
        &nydusd_binary,
        Some(FirecrackerConfigPaths {
            binary: &fc_binary,
            kernel_image: &kernel,
            initrd: Some(&initrd),
        }),
        timeouts,
    );
    if live {
        value["mem"] = json!({
            "capture": "live_deferred",
            "land": "deferred",
            "dirty": "union",
            "prefault": "required",
            "root_guard": "swap_clean",
            "sparse": true,
            "flatten_every": 16,
        });
    }
    let config = parse_config(value);
    let media = sandbox_media_paths(&config);
    MockSandboxFixture {
        config,
        media,
        state_dir: dir.join("state"),
    }
}

pub fn paths_for(config: &RuntimeConfigV1, state_dir: &Path) -> SandboxPaths {
    derive_sandbox_paths(config, state_dir).expect("derive sandbox paths")
}

// ---------------------------------------------------------------------------
// Process / log helpers
// ---------------------------------------------------------------------------

pub fn state_processes(state_dir: &Path) -> Vec<ProcessRecord> {
    let mut processes = Vec::new();
    let Ok(entries) = fs::read_dir(state_dir) else {
        return processes;
    };
    for entry in entries.flatten() {
        if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
            continue;
        }
        let store = ProcessStateStore::in_dir(&entry.path());
        if let Ok(Some(record)) = store.read() {
            processes.extend(record.processes);
        }
    }
    processes
}

pub fn find_process<'a>(processes: &'a [ProcessRecord], role: &str) -> Option<&'a ProcessRecord> {
    processes.iter().find(|record| record.role == role)
}

pub fn process_is_alive(identity: &agentvfs::sandbox_runtime::FcProcessIdentity) -> bool {
    matches!(
        observe_process(identity).expect("observe process"),
        ProcessObservation::Running { .. }
    )
}

pub fn process_is_gone(identity: &agentvfs::sandbox_runtime::FcProcessIdentity) -> bool {
    matches!(
        observe_process(identity).expect("observe process"),
        ProcessObservation::Gone | ProcessObservation::PidReused { .. }
    )
}

pub fn wait_process_gone(
    identity: &agentvfs::sandbox_runtime::FcProcessIdentity,
    timeout: Duration,
) -> bool {
    wait_until(timeout, || process_is_gone(identity))
}

pub fn kill_pid(pid: u32, signal: i32) {
    // SAFETY: plain kill syscall wrapper.
    let rc = unsafe { libc::kill(pid as libc::pid_t, signal) };
    if rc != 0 {
        let error = io::Error::last_os_error();
        assert_eq!(
            error.raw_os_error(),
            Some(libc::ESRCH),
            "kill({pid}, {signal}) failed: {error}"
        );
    }
}

pub fn read_proc_cmdline(pid: u32) -> String {
    let bytes = fs::read(format!("/proc/{pid}/cmdline")).expect("read cmdline");
    String::from_utf8_lossy(&bytes).replace('\0', " ")
}

pub fn read_proc_environ(pid: u32) -> Vec<u8> {
    fs::read(format!("/proc/{pid}/environ")).expect("read environ")
}

pub fn is_socket(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_socket())
        .unwrap_or(false)
}

pub fn is_fifo(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_fifo())
        .unwrap_or(false)
}

pub fn file_mode(path: &Path) -> u32 {
    fs::metadata(path).expect("stat file").permissions().mode() & 0o777
}

pub fn wait_file_contains(path: &Path, needle: &str, timeout: Duration) -> bool {
    wait_until(timeout, || {
        fs::read_to_string(path)
            .map(|text| text.contains(needle))
            .unwrap_or(false)
    })
}

pub struct LogScanner {
    path: PathBuf,
    offset: u64,
    pending: Vec<u8>,
}

impl LogScanner {
    pub fn from_end(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let offset = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        Self {
            path,
            offset,
            pending: Vec::new(),
        }
    }

    pub fn poll(&mut self) -> Vec<String> {
        let Ok(mut file) = fs::File::open(&self.path) else {
            return Vec::new();
        };
        let length = file.metadata().map(|meta| meta.len()).unwrap_or(0);
        if length < self.offset {
            self.offset = 0;
            self.pending.clear();
        }
        if length <= self.offset {
            return Vec::new();
        }
        use std::io::{Seek, SeekFrom};
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return Vec::new();
        }
        let mut bytes = Vec::new();
        if file.read_to_end(&mut bytes).is_err() {
            return Vec::new();
        }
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
        lines
    }

    pub fn wait_for_prefix(&mut self, prefix: &str, timeout: Duration) -> Option<String> {
        let deadline = Instant::now() + timeout;
        loop {
            for line in self.poll() {
                if line.starts_with(prefix) {
                    return Some(line);
                }
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

pub fn guest_send(fifo: &Path, line: &str) {
    let mut file = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(fifo)
        .expect("open guest fifo for write");
    let mut payload = line.as_bytes().to_vec();
    payload.push(b'\n');
    file.write_all(&payload).expect("write guest fifo");
    file.flush().expect("flush guest fifo");
}

pub fn guest_write(
    fifo: &Path,
    scanner: &mut LogScanner,
    path: &str,
    content: &str,
    timeout: Duration,
) {
    guest_send(fifo, &format!("WRITE {path} {content}"));
    let ack = scanner
        .wait_for_prefix(&format!("WRITE_ACK {path}"), timeout)
        .unwrap_or_else(|| panic!("guest did not acknowledge WRITE {path}"));
    assert_eq!(ack, format!("WRITE_ACK {path}"));
}

pub fn guest_read(fifo: &Path, scanner: &mut LogScanner, path: &str, timeout: Duration) -> String {
    guest_send(fifo, &format!("READ {path}"));
    let prefix = format!("READ_ACK {path} ");
    let line = scanner
        .wait_for_prefix(&prefix, timeout)
        .unwrap_or_else(|| panic!("guest did not acknowledge READ {path}"));
    line[prefix.len()..].to_string()
}

pub fn guest_ping(fifo: &Path, scanner: &mut LogScanner, timeout: Duration) {
    guest_send(fifo, "PING");
    assert!(
        scanner.wait_for_prefix("GUEST_PONG", timeout).is_some(),
        "guest did not answer PING"
    );
}

pub fn guest_ram_set(
    fifo: &Path,
    scanner: &mut LogScanner,
    name: &str,
    value: &str,
    timeout: Duration,
) {
    guest_send(fifo, &format!("RAM_SET {name} {value}"));
    let ack = scanner
        .wait_for_prefix(&format!("RAM_SET_ACK {name}"), timeout)
        .unwrap_or_else(|| panic!("guest did not acknowledge RAM_SET {name}"));
    assert_eq!(ack, format!("RAM_SET_ACK {name}"));
}

pub fn guest_ram_get(fifo: &Path, scanner: &mut LogScanner, name: &str, timeout: Duration) -> String {
    guest_send(fifo, &format!("RAM_GET {name}"));
    let ack = format!("RAM_ACK {name}");
    let with_value = format!("RAM_ACK {name} ");
    let line = scanner
        .wait_for_prefix(&ack, timeout)
        .unwrap_or_else(|| panic!("guest did not acknowledge RAM_GET {name}"));
    if line == ack {
        String::new()
    } else if let Some(value) = line.strip_prefix(&with_value) {
        value.to_string()
    } else {
        panic!("unexpected RAM_ACK line {line:?} for {name}");
    }
}

// ---------------------------------------------------------------------------
// Scripted mock Unix HTTP server
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct MockRequest {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
}

impl MockRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn json_body(&self) -> Value {
        serde_json::from_str(self.body.as_deref().unwrap_or("null"))
            .unwrap_or_else(|error| panic!("mock request body is not JSON: {error} ({self:?})"))
    }
}

pub enum MockReply {
    Response {
        status: u16,
        body: String,
    },
    Raw(Vec<u8>),
    DelayResponse {
        delay_ms: u64,
        status: u16,
        body: String,
    },
    Close,
}

impl MockReply {
    pub fn ok_json(value: Value) -> Self {
        MockReply::Response {
            status: 200,
            body: value.to_string(),
        }
    }

    pub fn status(status: u16, body: impl Into<String>) -> Self {
        MockReply::Response {
            status,
            body: body.into(),
        }
    }

    pub fn empty_ok() -> Self {
        MockReply::Response {
            status: 204,
            body: String::new(),
        }
    }
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

fn mock_response_bytes(status: u16, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        status_reason(status),
        body.len()
    )
    .into_bytes()
}

fn read_mock_request(stream: &mut UnixStream) -> Option<MockRequest> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(read) => {
                raw.extend_from_slice(&chunk[..read]);
                if let Some(position) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
                    break position;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    };
    let header_text = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next()?;
    let mut request_parts = request_line.split_whitespace();
    let method = request_parts.next()?.to_string();
    let path = request_parts.next()?.to_string();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_string();
            let value = value.trim().to_string();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().ok()?;
            }
            headers.push((name, value));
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
    let body = if raw.len() >= body_start + content_length && content_length > 0 {
        Some(String::from_utf8_lossy(&raw[body_start..body_start + content_length]).into_owned())
    } else if headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        && content_length == 0
    {
        Some(String::new())
    } else {
        None
    };
    Some(MockRequest {
        method,
        path,
        headers,
        body,
    })
}

fn write_mock_reply(stream: &mut UnixStream, reply: &MockReply) {
    match reply {
        MockReply::Response { status, body } => {
            let _ = stream.write_all(&mock_response_bytes(*status, body));
        }
        MockReply::Raw(bytes) => {
            let _ = stream.write_all(bytes);
        }
        MockReply::DelayResponse {
            delay_ms,
            status,
            body,
        } => {
            thread::sleep(Duration::from_millis(*delay_ms));
            let _ = stream.write_all(&mock_response_bytes(*status, body));
        }
        MockReply::Close => {}
    }
    let _ = stream.flush();
}

pub struct MockHttpServer {
    path: PathBuf,
    requests: Arc<Mutex<Vec<MockRequest>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MockHttpServer {
    pub fn start<F>(path: &Path, handler: F) -> io::Result<Self>
    where
        F: Fn(&MockRequest) -> MockReply + Send + 'static,
    {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let listener = UnixListener::bind(path)?;
        listener.set_nonblocking(true)?;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_requests = Arc::clone(&requests);
        let thread_stop = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("mock-http-server".into())
            .spawn(move || {
                while !thread_stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            if let Some(request) = read_mock_request(&mut stream) {
                                let reply = handler(&request);
                                lock(&thread_requests).push(request);
                                write_mock_reply(&mut stream, &reply);
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            })?;
        Ok(Self {
            path: path.to_path_buf(),
            requests,
            stop,
            thread: Some(thread),
        })
    }

    pub fn requests(&self) -> Vec<MockRequest> {
        lock(&self.requests).clone()
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = fs::remove_file(&self.path);
    }
}

/// Bound Unix listener kept alive solely so `is_socket_file`-style probes
/// observe a live socket file.
pub struct BoundSocketFile {
    path: PathBuf,
    _listener: UnixListener,
}

impl BoundSocketFile {
    pub fn bind(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let listener = UnixListener::bind(path)?;
        Ok(Self {
            path: path.to_path_buf(),
            _listener: listener,
        })
    }
}

impl Drop for BoundSocketFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}
