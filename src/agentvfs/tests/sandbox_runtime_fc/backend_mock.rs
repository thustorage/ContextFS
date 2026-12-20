use std::collections::BTreeMap;
use std::fs;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use agentvfs::commit::Commit;
use agentvfs::hash::Hash;
use agentvfs::object_store::ObjectStore;
use agentvfs::sandbox_runtime::sandbox_runtime_fc::{
    derived_sockets_checked, ensure_fifo, render_nydusd_config, sandbox_media_paths,
    FirecrackerBackend, FC_MAX_UNIX_SOCKET_BYTES, GUEST_READY_MARKER,
};
use agentvfs::sandbox_runtime::sandbox_runtime_service::{
    one_shot_line, BackendCall, RuntimeService, RuntimeServiceConfig, SandboxBackend,
};
use agentvfs::sandbox_runtime::{
    CaptureMode, CheckpointReceipt, CheckpointRef, CheckpointWatermark, DerivedSockets,
    OperationBody, OperationId, PendingRecoveryOutcome, ResumeMode, RuntimeConfigV1, RuntimeError,
    RuntimeResponse, SandboxHandle, SandboxState, StatusReceipt, TruthAuthority,
};
use agentvfs::sandbox_runtime_process::{
    probe_unix_socket, process_identity, ProcessError, ProcessIdentity, ProcessRecord,
    ProcessStateRecord, ProcessStateStatus, ProcessStateStore, SocketProbe,
};
use serde_json::{json, Value};

use agentvfs::hash::hash_to_hex;

use crate::common::{
    create_request, expect_checkpoint, expect_error, expect_lifecycle, expect_ok, expect_recovery,
    expect_rollback, expect_status, file_mode, find_process, guest_ping, guest_read, guest_write,
    handle, hex_bytes, is_fifo, is_socket, kill_pid, lock, parse_hash_hex, paths_for,
    prepare_mock_sandbox, process_is_alive, request, serial_guard, state_processes,
    wait_file_contains, wait_process_gone, wait_until, BoundSocketFile, LogScanner, MockHttpServer,
    MockReply, MockRequest, TestDir, Timeouts,
};

#[derive(Clone, Debug)]
enum MockFailure {
    Status(u16),
    MalformedJson,
    MissingCommit,
    Delay {
        delay_ms: u64,
        status: u16,
        body: String,
    },
}

fn failure_reply(failure: MockFailure) -> MockReply {
    match failure {
        MockFailure::Status(status) => {
            MockReply::status(status, "{\"fault_message\":\"mock failure\"}")
        }
        MockFailure::MalformedJson => MockReply::Response {
            status: 200,
            body: "{\"root\":".into(),
        },
        MockFailure::MissingCommit => MockReply::ok_json(json!({"root": hex_bytes(0xaa)})),
        MockFailure::Delay {
            delay_ms,
            status,
            body,
        } => MockReply::DelayResponse {
            delay_ms,
            status,
            body,
        },
    }
}

struct NydusdMockState {
    branch: String,
    head: Option<String>,
    commit: Option<String>,
    next_root: String,
    next_commit: String,
    objects: u64,
    trees: BTreeMap<String, String>,
    status_failure: Option<u16>,
    checkpoint_failure: Option<MockFailure>,
    rollback_failure: Option<MockFailure>,
}

impl NydusdMockState {
    fn new(branch: &str) -> Self {
        Self {
            branch: branch.to_string(),
            head: None,
            commit: None,
            next_root: hex_bytes(0xa1),
            next_commit: hex_bytes(0xb1),
            objects: 3,
            trees: BTreeMap::new(),
            status_failure: None,
            checkpoint_failure: None,
            rollback_failure: None,
        }
    }
}

fn handle_nydusd(state: &Arc<Mutex<NydusdMockState>>, request: &MockRequest) -> MockReply {
    let mut state = lock(state);
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/api/v2/agentvfs/status") => {
            if let Some(status) = state.status_failure {
                return MockReply::status(status, "{\"fault_message\":\"mock status failure\"}");
            }
            MockReply::ok_json(json!({
                "branch": state.branch,
                "head": state.head,
                "commit": state.commit,
                "refs": [],
                "commit_refs": [],
                "live_nodes": 0,
                "allocated_nodes": 0,
                "pending_objects": 0,
                "entry_timeout_secs": 1.0,
                "attr_timeout_secs": 1.0,
            }))
        }
        ("POST", "/api/v2/agentvfs/checkpoint") => {
            if let Some(failure) = state.checkpoint_failure.take() {
                return failure_reply(failure);
            }
            let root = state.next_root.clone();
            let commit = state.next_commit.clone();
            state.trees.insert(commit.clone(), root.clone());
            state.head = Some(root.clone());
            state.commit = Some(commit.clone());
            MockReply::ok_json(json!({
                "root": root,
                "commit": commit,
                "objects": state.objects,
                "harvest": null,
            }))
        }
        ("POST", "/api/v2/agentvfs/rollback") => {
            if let Some(failure) = state.rollback_failure.take() {
                return failure_reply(failure);
            }
            let body = request.json_body();
            let root = body
                .get("root")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let tree = state
                .trees
                .get(&root)
                .cloned()
                .unwrap_or_else(|| root.clone());
            state.commit = Some(root.clone());
            state.head = Some(tree);
            MockReply::ok_json(json!({
                "branch": state.branch,
                "head": root,
                "delta": {"ops": [], "open_rewound": []},
            }))
        }
        _ => MockReply::status(404, "{\"error\":\"no route\"}"),
    }
}

#[derive(Default)]
struct FcMockState {
    patches: Vec<String>,
    puts: Vec<(String, Value)>,
    fail_put: Option<(String, u16)>,
    fail_patch_status: Option<u16>,
    delay_patch_ms: Option<u64>,
    drop_pause_once: bool,
    fail_resume_status: Option<u16>,
}

fn handle_fc(state: &Arc<Mutex<FcMockState>>, request: &MockRequest) -> MockReply {
    let mut state = lock(state);
    match (request.method.as_str(), request.path.as_str()) {
        ("PATCH", "/vm") => {
            let body = request.json_body();
            let action = body
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            state.patches.push(action.clone());
            if action == "Paused" && state.drop_pause_once {
                state.drop_pause_once = false;
                return MockReply::Close;
            }
            if action == "Resumed" {
                if let Some(status) = state.fail_resume_status.take() {
                    return MockReply::status(
                        status,
                        "{\"fault_message\":\"mock resume failure\"}",
                    );
                }
            }
            if let Some(status) = state.fail_patch_status.take() {
                return MockReply::status(status, "{\"fault_message\":\"mock patch failure\"}");
            }
            if let Some(delay_ms) = state.delay_patch_ms.take() {
                return MockReply::DelayResponse {
                    delay_ms,
                    status: 204,
                    body: String::new(),
                };
            }
            MockReply::empty_ok()
        }
        ("PUT", path) => {
            if let Some((fail_path, status)) = state.fail_put.clone() {
                if fail_path == path {
                    state.fail_put = None;
                    return MockReply::status(status, "{\"fault_message\":\"mock put failure\"}");
                }
            }
            let body = request.json_body();
            state.puts.push((path.to_string(), body));
            MockReply::empty_ok()
        }
        _ => MockReply::status(404, "{\"error\":\"no route\"}"),
    }
}

struct MockSandbox {
    service: RuntimeService,
    #[allow(dead_code)]
    backend: Arc<FirecrackerBackend>,
    api_server: MockHttpServer,
    _fc_server: MockHttpServer,
    _vhost: BoundSocketFile,
    _dir: TestDir,
    config: RuntimeConfigV1,
    media: agentvfs::sandbox_runtime::sandbox_runtime_fc::SandboxMediaPaths,
    sockets: DerivedSockets,
    nydusd_state: Arc<Mutex<NydusdMockState>>,
    fc_state: Arc<Mutex<FcMockState>>,
    state_dir: PathBuf,
    sandbox: SandboxHandle,
    op_counter: u64,
}

impl MockSandbox {
    fn create_only(dir: TestDir, timeouts: Timeouts, sandbox_id: &str) -> Self {
        Self::create_only_mode(dir, timeouts, sandbox_id, false)
    }

    fn create_only_live(dir: TestDir, timeouts: Timeouts, sandbox_id: &str) -> Self {
        Self::create_only_mode(dir, timeouts, sandbox_id, true)
    }

    fn create_only_mode(
        dir: TestDir,
        timeouts: Timeouts,
        sandbox_id: &str,
        live: bool,
    ) -> Self {
        let fixture = if live {
            crate::common::prepare_mock_live_sandbox(&dir, &timeouts)
        } else {
            prepare_mock_sandbox(&dir, &timeouts)
        };
        let config = fixture.config;
        let media = sandbox_media_paths(&config);
        let sockets = derived_sockets_checked(&config).expect("derived sockets");
        let nydusd_state = Arc::new(Mutex::new(NydusdMockState::new(&config.branch)));
        let cfg_path = media.nydusd_config.clone();
        let vhost_path = sockets.vhost.clone();
        let api_path = sockets.nydusd_api.clone();
        let state_for_thread = Arc::clone(&nydusd_state);
        let starter = thread::spawn(move || {
            assert!(
                wait_until(Duration::from_secs(5), || cfg_path.exists()),
                "nydusd config {} never rendered",
                cfg_path.display()
            );
            let vhost = BoundSocketFile::bind(&vhost_path).expect("bind mock vhost socket");
            let api = MockHttpServer::start(&api_path, move |request| {
                handle_nydusd(&state_for_thread, request)
            })
            .expect("start mock nydusd api");
            (vhost, api)
        });
        let backend = Arc::new(FirecrackerBackend::new());
        let state_dir = fixture.state_dir;
        let service_backend: Arc<dyn SandboxBackend> = backend.clone();
        let service = RuntimeService::open(RuntimeServiceConfig {
            state_dir: state_dir.clone(),
            backend: service_backend,
        })
        .expect("open runtime service");
        let sandbox = handle(sandbox_id, 1);
        let response = service.handle_request(create_request("create-1", &sandbox, &config));
        let receipt = expect_lifecycle(expect_ok(response));
        assert_eq!(receipt.state, SandboxState::Preparing);
        let (vhost, api_server) = starter.join().expect("starter thread");
        let fc_state = Arc::new(Mutex::new(FcMockState::default()));
        let fc_state_thread = Arc::clone(&fc_state);
        let fc_server = MockHttpServer::start(&sockets.firecracker_api, move |request| {
            handle_fc(&fc_state_thread, request)
        })
        .expect("start mock fc api");
        Self {
            service,
            backend,
            api_server,
            _fc_server: fc_server,
            _vhost: vhost,
            _dir: dir,
            config,
            media,
            sockets,
            nydusd_state,
            fc_state,
            state_dir,
            sandbox,
            op_counter: 1,
        }
    }

    fn create_and_start(dir: TestDir, timeouts: Timeouts, sandbox_id: &str) -> Self {
        let mut sandbox = Self::create_only(dir, timeouts, sandbox_id);
        let response = sandbox.send(OperationBody::Start);
        let receipt = expect_lifecycle(expect_ok(response));
        assert_eq!(receipt.state, SandboxState::Running);
        sandbox
    }

    fn create_and_start_live(dir: TestDir, timeouts: Timeouts, sandbox_id: &str) -> Self {
        let mut sandbox = Self::create_only_live(dir, timeouts, sandbox_id);
        let response = sandbox.send(OperationBody::Start);
        let receipt = expect_lifecycle(expect_ok(response));
        assert_eq!(receipt.state, SandboxState::Running);
        sandbox
    }

    fn next_op_id(&mut self) -> String {
        self.op_counter += 1;
        format!("op-{}", self.op_counter)
    }

    fn send(&mut self, body: OperationBody) -> RuntimeResponse {
        let op_id = self.next_op_id();
        self.service
            .handle_request(request(&op_id, &self.sandbox, body))
    }

    fn set_next_checkpoint(&self, root: &str, commit: &str) {
        let mut state = lock(&self.nydusd_state);
        state.next_root = root.to_string();
        state.next_commit = commit.to_string();
    }

    fn checkpoint_ok(&mut self, root_byte: u8, commit_byte: u8) -> (CheckpointReceipt, Hash, Hash) {
        let root_hex = hex_bytes(root_byte);
        let commit_hex = hex_bytes(commit_byte);
        self.set_next_checkpoint(&root_hex, &commit_hex);
        let receipt = expect_checkpoint(expect_ok(self.send(OperationBody::Checkpoint)));
        receipt
            .validate(CaptureMode::FsOnly)
            .expect("fs_only receipt validates");
        let root = parse_hash_hex(&root_hex);
        let commit = parse_hash_hex(&commit_hex);
        assert_eq!(receipt.tree_root, root);
        assert_eq!(receipt.commit, Some(commit));
        (receipt, root, commit)
    }

    fn rollback_to(&mut self, target: Hash) -> RuntimeResponse {
        self.send(OperationBody::Rollback {
            target: CheckpointRef {
                commit: target,
                manifest: None,
                generation: 1,
            },
            mode: ResumeMode::Inplace,
        })
    }

    fn status(&mut self) -> StatusReceipt {
        expect_status(expect_ok(self.send(OperationBody::Status)))
    }

    fn processes(&self) -> Vec<ProcessRecord> {
        state_processes(&self.state_dir)
    }

    fn identity(&self, role: &str) -> ProcessIdentity {
        find_process(&self.processes(), role)
            .unwrap_or_else(|| panic!("missing process record for role {role}"))
            .identity
            .expect("process identity")
    }

    fn set_fc_mode(&self, mode: &str) {
        fs::write(self.config.socket_dir.join("mock-fc-mode"), mode).expect("write fc mode");
        fs::write(self.config.sandbox_dir.join("mock-fc-mode"), mode).expect("write fc mode");
    }

    fn patches(&self) -> Vec<String> {
        lock(&self.fc_state).patches.clone()
    }

    fn puts(&self) -> Vec<(String, Value)> {
        lock(&self.fc_state).puts.clone()
    }

    fn guest_log(&self) -> PathBuf {
        self.media.guest_log.clone()
    }

    fn guest_scanner(&self) -> LogScanner {
        LogScanner::from_end(&self.media.guest_log)
    }

    fn nydusd_requests(&self) -> Vec<MockRequest> {
        self.api_server.requests()
    }

    fn assert_cleanup(&self, identities: &[ProcessIdentity]) {
        for identity in identities {
            assert!(
                wait_process_gone(identity, Duration::from_secs(3)),
                "process leaked: pid {} start {}",
                identity.pid,
                identity.start_time_ticks
            );
        }
        for path in [
            &self.sockets.vhost,
            &self.sockets.nydusd_api,
            &self.sockets.firecracker_api,
        ] {
            assert!(
                !is_socket(path) && !path.exists(),
                "socket leaked: {}",
                path.display()
            );
        }
        assert!(
            !is_fifo(&self.media.fifo) && !self.media.fifo.exists(),
            "fifo leaked: {}",
            self.media.fifo.display()
        );
    }
}

fn seed_cas_store(store_path: &Path, branch: &str, trees: &[Hash]) -> Vec<Hash> {
    fs::create_dir_all(store_path).expect("create store dir");
    let store = ObjectStore::new_pack(store_path);
    store.init_layout().expect("init pack store");
    let mut parent: Option<Hash> = None;
    let mut commits = Vec::new();
    for (index, tree) in trees.iter().enumerate() {
        let parents = parent.into_iter().collect();
        let commit = Commit::new(*tree, parents, (index + 1) as u64);
        let hash = store.write_commit(&commit).expect("write commit");
        commits.push(hash);
        parent = Some(hash);
    }
    let head = *commits.last().expect("non-empty chain");
    store.write_ref(branch, &head).expect("write branch ref");
    drop(store);
    commits
}

fn spawn_orphan_sleep() -> (u32, ProcessIdentity) {
    let output = std::process::Command::new("/bin/sh")
        .args(["-c", "sleep 300 >/dev/null 2>&1 & echo $!"])
        .output()
        .expect("spawn reparented sleep");
    assert!(output.status.success(), "helper shell failed");
    let pid: u32 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .expect("sleep pid");
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match process_identity(pid) {
            Ok(identity) => return (pid, identity),
            Err(error) => {
                assert!(Instant::now() < deadline, "identity for {pid}: {error}");
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

fn bind_stale_socket(path: &Path) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create socket parent");
    }
    let listener = UnixListener::bind(path).expect("bind stale socket");
    drop(listener);
}

#[test]
fn mock_full_lifecycle_payloads_checkpoint_failure_and_stop() {
    let _guard = serial_guard();
    let dir = TestDir::new("mb1");
    let mut sandbox = MockSandbox::create_and_start(dir, Timeouts::mock(), "sb-mock");

    // Short socket paths and rendered config are real artifacts under fc1.
    for socket in [
        &sandbox.sockets.vhost,
        &sandbox.sockets.nydusd_api,
        &sandbox.sockets.firecracker_api,
    ] {
        assert!(socket.as_os_str().len() <= FC_MAX_UNIX_SOCKET_BYTES);
        assert!(socket.as_os_str().len() <= 107);
        assert!(is_socket(socket), "missing socket {}", socket.display());
    }
    assert!(sandbox.media.nydusd_config.is_file());
    assert_eq!(file_mode(&sandbox.media.nydusd_config), 0o600);
    let on_disk: Value =
        serde_json::from_slice(&fs::read(&sandbox.media.nydusd_config).unwrap()).unwrap();
    assert_eq!(on_disk, render_nydusd_config(&sandbox.config).unwrap());
    assert!(is_fifo(&sandbox.media.fifo));
    assert_eq!(file_mode(&sandbox.media.fifo), 0o600);
    assert!(wait_file_contains(
        &sandbox.media.guest_log,
        GUEST_READY_MARKER,
        Duration::from_secs(2)
    ));
    let mut scanner = sandbox.guest_scanner();
    guest_ping(&sandbox.media.fifo, &mut scanner, Duration::from_secs(2));
    guest_write(
        &sandbox.media.fifo,
        &mut scanner,
        "/mock-note.txt",
        "MOCK_VALUE",
        Duration::from_secs(2),
    );
    assert_eq!(
        guest_read(
            &sandbox.media.fifo,
            &mut scanner,
            "/mock-note.txt",
            Duration::from_secs(2)
        ),
        "MOCK_VALUE"
    );

    let nydusd_id = sandbox.identity("nydusd");
    let fc_id = sandbox.identity("firecracker");
    assert!(process_is_alive(&nydusd_id));
    assert!(process_is_alive(&fc_id));
    assert_eq!(sandbox.backend.tracked_runtime_count(), 1);

    let puts = sandbox.puts();
    let put_paths: Vec<&str> = puts.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(
        put_paths,
        vec![
            "/machine-config",
            "/boot-source",
            "/fs/agentvfs",
            "/actions"
        ]
    );
    assert_eq!(puts[0].1, json!({"vcpu_count": 1, "mem_size_mib": 512}));
    assert_eq!(
        puts[1].1["kernel_image_path"],
        json!(sandbox
            .config
            .firecracker
            .as_ref()
            .unwrap()
            .kernel_image
            .to_string_lossy())
    );
    assert!(puts[1].1.get("initrd_path").is_some());
    assert_eq!(
        puts[1].1["boot_args"],
        json!("console=ttyS0 reboot=k panic=1 pci=off")
    );
    assert_eq!(
        puts[2].1,
        json!({
            "fs_id": "agentvfs",
            "socket": "vhost.sock",
            "tag": "agentvfs",
        })
    );
    assert_eq!(puts[3].1, json!({"action_type": "InstanceStart"}));

    let status = sandbox.status();
    assert_eq!(status.state, SandboxState::Running);
    assert_eq!(status.capture_mode, CaptureMode::FsOnly);
    assert!(status.last_published.is_none());
    assert!(status.pending.is_none());

    let (checkpoint, tree_a, commit_a) = sandbox.checkpoint_ok(0xa1, 0xb1);
    assert_eq!(checkpoint.state, SandboxState::Running);
    assert_eq!(checkpoint.watermark, CheckpointWatermark::Published);
    assert!(checkpoint.lineage_advanced);
    assert!(checkpoint.manifest.is_none());
    assert!(checkpoint.manifest_depth.is_none());
    assert!(checkpoint.runtime_snapshot_ref.is_none());
    assert!(checkpoint.runtime_compat.is_none());
    assert!(checkpoint.timings.total_us > 0);
    assert_eq!(checkpoint.tree_root, tree_a);
    assert_eq!(checkpoint.commit, Some(commit_a));

    let nydusd_requests = sandbox.nydusd_requests();
    let checkpoint_request = nydusd_requests
        .iter()
        .find(|request| request.path == "/api/v2/agentvfs/checkpoint")
        .expect("checkpoint request recorded");
    assert_eq!(checkpoint_request.method, "POST");
    assert!(checkpoint_request.body.is_none());
    assert!(checkpoint_request.header("content-length").is_none());

    let status = sandbox.status();
    assert_eq!(status.state, SandboxState::Running);
    assert_eq!(status.last_published.unwrap().commit, commit_a);
    assert_eq!(sandbox.patches(), vec!["Paused", "Resumed"]);

    // A nydusd HTTP 500 during checkpoint must resume the paused FC and
    // surface a structured error; the service then marks the sandbox Failed.
    let patches_before = sandbox.patches();
    lock(&sandbox.nydusd_state).checkpoint_failure = Some(MockFailure::Status(500));
    let accepted_before = nydusd_requests.len();
    let error = expect_error(sandbox.send(OperationBody::Checkpoint));
    match &error {
        RuntimeError::InvalidRequest { reason } => {
            assert!(reason.contains("checkpoint"), "{reason}");
            assert!(reason.contains("500"), "{reason}");
        }
        other => panic!("expected InvalidRequest, got {other:?}"),
    }
    let mut expected_patches = patches_before;
    expected_patches.extend(["Paused".to_string(), "Resumed".to_string()]);
    assert_eq!(sandbox.patches(), expected_patches);
    assert!(process_is_alive(&fc_id));
    assert!(sandbox.nydusd_requests().len() > accepted_before);
    let status = sandbox.status();
    assert_eq!(status.state, SandboxState::Failed);

    let stopped = expect_lifecycle(expect_ok(sandbox.send(OperationBody::Kill)));
    assert_eq!(stopped.state, SandboxState::Stopped);
    assert_eq!(sandbox.backend.tracked_runtime_count(), 0);
    let processes = sandbox.processes();
    assert_eq!(
        find_process(&processes, "nydusd").unwrap().status,
        ProcessStateStatus::Stopped
    );
    assert_eq!(
        find_process(&processes, "firecracker").unwrap().status,
        ProcessStateStatus::Stopped
    );
    sandbox.assert_cleanup(&[nydusd_id, fc_id]);

    let status = sandbox.status();
    assert_eq!(status.state, SandboxState::Stopped);
    assert_eq!(status.last_published.unwrap().commit, commit_a);
}

#[test]
fn mock_rollback_inplace_drain_go_and_http_failure() {
    let _guard = serial_guard();
    let dir = TestDir::new("mb2");
    let mut sandbox = MockSandbox::create_and_start(dir, Timeouts::mock(), "sb-rb");
    let (_, _, commit_a) = sandbox.checkpoint_ok(0xa2, 0xb2);
    let fc_id = sandbox.identity("firecracker");
    let nydusd_id = sandbox.identity("nydusd");
    let patches_before = sandbox.patches();

    let rollback = expect_rollback(expect_ok(sandbox.rollback_to(commit_a)));
    rollback.validate().expect("rollback receipt validates");
    assert_eq!(rollback.state, SandboxState::Running);
    assert_eq!(rollback.target_commit, commit_a);
    assert!(rollback.target_manifest.is_none());
    assert_eq!(rollback.mode, ResumeMode::Inplace);
    assert_eq!(rollback.generation, 1);
    assert!(!rollback.resume_token.as_str().is_empty());
    assert!(rollback.resume_token.as_str().contains("inplace"));
    assert!(rollback.timings.drain_us > 0, "{:?}", rollback.timings);
    assert!(rollback.timings.fs_us > 0, "{:?}", rollback.timings);
    assert!(rollback.timings.resume_us > 0, "{:?}", rollback.timings);
    assert!(rollback.timings.total_us > 0);
    assert_eq!(
        sandbox.patches(),
        patches_before,
        "rollback must not pause FC"
    );

    let guest_log = fs::read_to_string(sandbox.guest_log()).unwrap();
    assert!(guest_log.contains("RBDRAIN_SYNCED seq=1"), "{guest_log}");
    assert!(guest_log.contains("GO_ACK seq=1"), "{guest_log}");
    assert!(!guest_log.contains("RBDRAIN_WATCHDOG"), "{guest_log}");

    let rollback_requests: Vec<MockRequest> = sandbox
        .nydusd_requests()
        .into_iter()
        .filter(|request| request.path == "/api/v2/agentvfs/rollback")
        .collect();
    assert_eq!(rollback_requests.len(), 1);
    assert_eq!(rollback_requests[0].method, "POST");
    assert_eq!(
        rollback_requests[0].json_body(),
        json!({
            "root": hash_to_hex(&commit_a),
            "include_delta": true,
            "include_rb_pack": false,
        })
    );
    assert_eq!(
        lock(&sandbox.nydusd_state).commit.as_deref(),
        Some(hash_to_hex(&commit_a).as_str())
    );
    let status = sandbox.status();
    assert_eq!(status.state, SandboxState::Running);
    assert_eq!(status.last_published.unwrap().commit, commit_a);

    // Rollback verb failure: guest is drained and released with GO, the
    // operation fails loudly, and the sandbox enters Failed.
    lock(&sandbox.nydusd_state).rollback_failure = Some(MockFailure::Status(400));
    let error = expect_error(sandbox.rollback_to(commit_a));
    match &error {
        RuntimeError::InvalidRequest { reason } => {
            assert!(reason.contains("rollback"), "{reason}");
            assert!(reason.contains("400"), "{reason}");
        }
        other => panic!("expected InvalidRequest, got {other:?}"),
    }
    assert!(
        wait_file_contains(&sandbox.guest_log(), "GO_ACK seq=2", Duration::from_secs(2)),
        "guest was not released after rollback HTTP failure: {}",
        fs::read_to_string(sandbox.guest_log()).unwrap_or_default()
    );
    assert_eq!(sandbox.status().state, SandboxState::Failed);
    assert!(process_is_alive(&fc_id));
    assert!(process_is_alive(&nydusd_id));

    let stopped = expect_lifecycle(expect_ok(sandbox.send(OperationBody::Kill)));
    assert_eq!(stopped.state, SandboxState::Stopped);
    sandbox.assert_cleanup(&[nydusd_id, fc_id]);
}

#[test]
fn mock_rollback_guest_drain_timeout_and_watchdog() {
    let _guard = serial_guard();

    // Guest never acks RBDRAIN_SYNCED: drain timeout fails before any swap.
    let dir = TestDir::new("mb3");
    let mut timeouts = Timeouts::mock();
    timeouts.quiesce_ms = 250;
    let mut sandbox = MockSandbox::create_and_start(dir, timeouts, "sb-drain");
    let (_, _, commit_a) = sandbox.checkpoint_ok(0xa3, 0xb3);
    let nydusd_id = sandbox.identity("nydusd");
    let fc_id = sandbox.identity("firecracker");
    sandbox.set_fc_mode("drain-no-ack");
    let started = Instant::now();
    let error = expect_error(sandbox.rollback_to(commit_a));
    match &error {
        RuntimeError::GuestQuiesceFailed { detail } => {
            assert!(detail.contains("RBDRAIN_SYNCED"), "{detail}");
        }
        other => panic!("expected GuestQuiesceFailed, got {other:?}"),
    }
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "drain timeout took {:?}",
        started.elapsed()
    );
    assert!(
        sandbox
            .nydusd_requests()
            .iter()
            .all(|request| request.path != "/api/v2/agentvfs/rollback"),
        "rollback verb must not run without a drain ack"
    );
    assert_eq!(sandbox.status().state, SandboxState::Failed);
    expect_lifecycle(expect_ok(sandbox.send(OperationBody::Kill)));
    sandbox.assert_cleanup(&[nydusd_id, fc_id]);

    // Guest watchdog fires during the ack->GO window.
    let dir = TestDir::new("mb4");
    let mut sandbox = MockSandbox::create_and_start(dir, Timeouts::mock(), "sb-watchdog");
    let (_, _, commit_a) = sandbox.checkpoint_ok(0xa4, 0xb4);
    let nydusd_id = sandbox.identity("nydusd");
    let fc_id = sandbox.identity("firecracker");
    sandbox.set_fc_mode("go-watchdog");
    let error = expect_error(sandbox.rollback_to(commit_a));
    match &error {
        RuntimeError::GuestQuiesceFailed { detail } => {
            assert!(detail.contains("watchdog"), "{detail}");
        }
        other => panic!("expected GuestQuiesceFailed, got {other:?}"),
    }
    assert_eq!(sandbox.status().state, SandboxState::Failed);
    expect_lifecycle(expect_ok(sandbox.send(OperationBody::Kill)));
    sandbox.assert_cleanup(&[nydusd_id, fc_id]);

    // Guest rejects GO.
    let dir = TestDir::new("mb5");
    let mut sandbox = MockSandbox::create_and_start(dir, Timeouts::mock(), "sb-gobad");
    let (_, _, commit_a) = sandbox.checkpoint_ok(0xa5, 0xb5);
    let nydusd_id = sandbox.identity("nydusd");
    let fc_id = sandbox.identity("firecracker");
    sandbox.set_fc_mode("go-bad");
    let error = expect_error(sandbox.rollback_to(commit_a));
    match &error {
        RuntimeError::GuestQuiesceFailed { detail } => {
            assert!(
                detail.contains("GO_BAD") || detail.contains("rejected GO"),
                "{detail}"
            );
        }
        other => panic!("expected GuestQuiesceFailed, got {other:?}"),
    }
    expect_lifecycle(expect_ok(sandbox.send(OperationBody::Kill)));
    sandbox.assert_cleanup(&[nydusd_id, fc_id]);
}

#[test]
fn mock_start_and_checkpoint_http_failures() {
    let _guard = serial_guard();

    // Start: Firecracker PUT /machine-config returns 500 -> structured error,
    // FC is killed, nydusd stays alive for Stop cleanup.
    let dir = TestDir::new("mb6");
    let mut sandbox = MockSandbox::create_only(dir, Timeouts::mock(), "sb-startfail");
    let nydusd_id = sandbox.identity("nydusd");
    lock(&sandbox.fc_state).fail_put = Some(("/machine-config".into(), 500));
    let error = expect_error(sandbox.send(OperationBody::Start));
    match &error {
        RuntimeError::InvalidRequest { reason } => {
            assert!(reason.contains("firecracker-config"), "{reason}");
            assert!(reason.contains("500"), "{reason}");
        }
        other => panic!("expected InvalidRequest, got {other:?}"),
    }
    assert!(!sandbox.media.fifo.exists());
    assert!(!sandbox.sockets.firecracker_api.exists());
    assert!(process_is_alive(&nydusd_id));
    assert!(find_process(&sandbox.processes(), "firecracker").is_none());
    assert_eq!(sandbox.status().state, SandboxState::Failed);
    let stopped = expect_lifecycle(expect_ok(sandbox.send(OperationBody::Stop)));
    assert_eq!(stopped.state, SandboxState::Stopped);
    assert!(wait_process_gone(&nydusd_id, Duration::from_secs(3)));
    assert_eq!(sandbox.backend.tracked_runtime_count(), 0);

    // Checkpoint: nydusd returns a malformed JSON body -> error + FC resume.
    let dir = TestDir::new("mb7");
    let mut sandbox = MockSandbox::create_and_start(dir, Timeouts::mock(), "sb-badjson");
    sandbox.checkpoint_ok(0xa7, 0xb7);
    let patches_before = sandbox.patches();
    lock(&sandbox.nydusd_state).checkpoint_failure = Some(MockFailure::MalformedJson);
    let fc_id = sandbox.identity("firecracker");
    let nydusd_id = sandbox.identity("nydusd");
    let error = expect_error(sandbox.send(OperationBody::Checkpoint));
    match &error {
        RuntimeError::InvalidRequest { reason } => {
            assert!(reason.contains("checkpoint"), "{reason}");
            assert!(reason.contains("JSON"), "{reason}");
        }
        other => panic!("expected InvalidRequest, got {other:?}"),
    }
    let mut expected_patches = patches_before;
    expected_patches.extend(["Paused".to_string(), "Resumed".to_string()]);
    assert_eq!(sandbox.patches(), expected_patches);
    assert!(process_is_alive(&fc_id));
    expect_lifecycle(expect_ok(sandbox.send(OperationBody::Kill)));
    sandbox.assert_cleanup(&[nydusd_id, fc_id]);

    // Checkpoint: response missing commit -> error + FC resume.
    let dir = TestDir::new("mb8");
    let mut sandbox = MockSandbox::create_and_start(dir, Timeouts::mock(), "sb-nocommit");
    sandbox.checkpoint_ok(0xa8, 0xb8);
    let patches_before = sandbox.patches();
    lock(&sandbox.nydusd_state).checkpoint_failure = Some(MockFailure::MissingCommit);
    let fc_id = sandbox.identity("firecracker");
    let nydusd_id = sandbox.identity("nydusd");
    let error = expect_error(sandbox.send(OperationBody::Checkpoint));
    match &error {
        RuntimeError::InvalidRequest { reason } => {
            assert!(reason.contains("missing commit"), "{reason}");
        }
        other => panic!("expected InvalidRequest, got {other:?}"),
    }
    let mut expected_patches = patches_before;
    expected_patches.extend(["Paused".to_string(), "Resumed".to_string()]);
    assert_eq!(sandbox.patches(), expected_patches);
    expect_lifecycle(expect_ok(sandbox.send(OperationBody::Kill)));
    sandbox.assert_cleanup(&[nydusd_id, fc_id]);

    // Checkpoint: FC pause times out -> Timeout(firecracker-pause), no
    // nydusd checkpoint request, no resume patch.
    let dir = TestDir::new("mb9");
    let mut timeouts = Timeouts::mock();
    timeouts.operation_ms = 120;
    let mut sandbox = MockSandbox::create_and_start(dir, timeouts, "sb-pause-timeout");
    sandbox.checkpoint_ok(0xa9, 0xb9);
    let patches_before = sandbox.patches();
    lock(&sandbox.fc_state).delay_patch_ms = Some(350);
    let fc_id = sandbox.identity("firecracker");
    let nydusd_id = sandbox.identity("nydusd");
    let checkpoints_before = sandbox
        .nydusd_requests()
        .iter()
        .filter(|request| request.path == "/api/v2/agentvfs/checkpoint")
        .count();
    let error = expect_error(sandbox.send(OperationBody::Checkpoint));
    match &error {
        RuntimeError::Timeout { phase, timeout_ms } => {
            assert_eq!(phase, "firecracker-pause");
            assert_eq!(*timeout_ms, 120);
        }
        other => panic!("expected Timeout, got {other:?}"),
    }
    assert_eq!(
        sandbox
            .nydusd_requests()
            .iter()
            .filter(|request| request.path == "/api/v2/agentvfs/checkpoint")
            .count(),
        checkpoints_before
    );
    let mut expected_patches = patches_before;
    expected_patches.push("Paused".to_string());
    assert_eq!(sandbox.patches(), expected_patches);
    assert!(process_is_alive(&fc_id));
    expect_lifecycle(expect_ok(sandbox.send(OperationBody::Kill)));
    sandbox.assert_cleanup(&[nydusd_id, fc_id]);

    // Checkpoint: FC pause HTTP 400 -> error without nydusd checkpoint.
    let dir = TestDir::new("mb10");
    let mut sandbox = MockSandbox::create_and_start(dir, Timeouts::mock(), "sb-pause-400");
    sandbox.checkpoint_ok(0xaa, 0xba);
    let patches_before = sandbox.patches();
    lock(&sandbox.fc_state).fail_patch_status = Some(400);
    let fc_id = sandbox.identity("firecracker");
    let nydusd_id = sandbox.identity("nydusd");
    let error = expect_error(sandbox.send(OperationBody::Checkpoint));
    match &error {
        RuntimeError::InvalidRequest { reason } => {
            assert!(reason.contains("firecracker-pause"), "{reason}");
            assert!(reason.contains("400"), "{reason}");
        }
        other => panic!("expected InvalidRequest, got {other:?}"),
    }
    let mut expected_patches = patches_before;
    expected_patches.push("Paused".to_string());
    assert_eq!(sandbox.patches(), expected_patches);
    expect_lifecycle(expect_ok(sandbox.send(OperationBody::Kill)));
    sandbox.assert_cleanup(&[nydusd_id, fc_id]);

    // Checkpoint: nydusd verb times out -> Timeout(checkpoint) + resume.
    let dir = TestDir::new("mb11");
    let mut timeouts = Timeouts::mock();
    timeouts.operation_ms = 120;
    let mut sandbox = MockSandbox::create_and_start(dir, timeouts, "sb-ckpt-timeout");
    sandbox.checkpoint_ok(0xab, 0xbb);
    let patches_before = sandbox.patches();
    lock(&sandbox.nydusd_state).checkpoint_failure = Some(MockFailure::Delay {
        delay_ms: 300,
        status: 200,
        body: "{\"root\":\"aa\",\"commit\":\"bb\"}".into(),
    });
    let fc_id = sandbox.identity("firecracker");
    let nydusd_id = sandbox.identity("nydusd");
    let error = expect_error(sandbox.send(OperationBody::Checkpoint));
    match &error {
        RuntimeError::Timeout { phase, timeout_ms } => {
            assert_eq!(phase, "checkpoint");
            assert_eq!(*timeout_ms, 120);
        }
        other => panic!("expected Timeout, got {other:?}"),
    }
    let mut expected_patches = patches_before;
    expected_patches.extend(["Paused".to_string(), "Resumed".to_string()]);
    assert_eq!(sandbox.patches(), expected_patches);
    assert!(process_is_alive(&fc_id));
    expect_lifecycle(expect_ok(sandbox.send(OperationBody::Kill)));
    sandbox.assert_cleanup(&[nydusd_id, fc_id]);
}

#[test]
fn mock_http_status_failure_during_create_timeout_and_recover() {
    let _guard = serial_guard();
    let dir = TestDir::new("mb12");
    let mut timeouts = Timeouts::mock();
    timeouts.ready_ms = 300;
    let fixture = prepare_mock_sandbox(&dir, &timeouts);
    let sockets = derived_sockets_checked(&fixture.config).unwrap();
    let mut nydusd_state = NydusdMockState::new(&fixture.config.branch);
    nydusd_state.status_failure = Some(500);
    let nydusd_state = Arc::new(Mutex::new(nydusd_state));
    let cfg_path = fixture.media.nydusd_config.clone();
    let vhost_path = sockets.vhost.clone();
    let api_path = sockets.nydusd_api.clone();
    let state_for_thread = Arc::clone(&nydusd_state);
    let starter = thread::spawn(move || {
        assert!(wait_until(Duration::from_secs(5), || cfg_path.exists()));
        let vhost = BoundSocketFile::bind(&vhost_path).expect("bind vhost");
        let api = MockHttpServer::start(&api_path, move |request| {
            handle_nydusd(&state_for_thread, request)
        })
        .expect("start api mock");
        (vhost, api)
    });
    let backend = Arc::new(FirecrackerBackend::new());
    let service_backend: Arc<dyn SandboxBackend> = backend.clone();
    let service = RuntimeService::open(RuntimeServiceConfig {
        state_dir: fixture.state_dir.clone(),
        backend: service_backend,
    })
    .unwrap();
    let sandbox = handle("sb-create-timeout", 1);
    let started = Instant::now();
    let error = expect_error(service.handle_request(create_request(
        "create-fail",
        &sandbox,
        &fixture.config,
    )));
    match &error {
        RuntimeError::Timeout { phase, timeout_ms } => {
            assert_eq!(phase, "nydusd-ready");
            assert_eq!(*timeout_ms, 300);
        }
        other => panic!("expected Timeout, got {other:?}"),
    }
    assert!(started.elapsed() < Duration::from_secs(3));
    let (vhost, api_server) = starter.join().expect("starter thread");
    // cleanup_failed_create unlinked the stale socket files even though the
    // mock listeners are still alive in-process.
    assert!(!sockets.vhost.exists());
    assert!(!sockets.nydusd_api.exists());
    assert!(!sockets.firecracker_api.exists());
    // The mock nydusd helper process was killed and reaped on timeout.
    let processes = state_processes(&fixture.state_dir);
    assert!(
        processes.is_empty(),
        "failed create must not persist processes"
    );
    // The state was marked Failed; Recover from Failed rebuilds an empty CAS.
    let status = expect_status(expect_ok(service.handle_request(request(
        "st-1",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Failed);
    // No helper nydusd process carrying this workdir may remain.
    let needle = fixture.config.sandbox_dir.to_string_lossy().to_string();
    for entry in fs::read_dir("/proc").unwrap().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if let Ok(cmdline) = fs::read(format!("/proc/{pid}/cmdline")) {
            let text = String::from_utf8_lossy(&cmdline);
            assert!(!text.contains(&needle), "leaked process {pid}: {text}");
        }
    }
    let recovery = expect_recovery(expect_ok(service.handle_request(request(
        "rec-1",
        &sandbox,
        OperationBody::Recover,
    ))));
    assert_eq!(recovery.committed_truth, TruthAuthority::Cas);
    assert!(recovery.head.is_none());
    assert!(recovery.checkpoints.is_empty());
    assert!(recovery.orphaned_commits.is_empty());
    assert!(!recovery.fabricated_publication);
    assert!(!recovery.lineage_advanced);
    let status = expect_status(expect_ok(service.handle_request(request(
        "st-2",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);
    drop(vhost);
    drop(api_server);
    drop(service);
    drop(backend);
}

#[test]
fn mock_stop_kill_recover_lease_and_cas_truth() {
    let _guard = serial_guard();

    // Stop -> seeded CAS truth -> Recover reconciles from CAS.
    let dir = TestDir::new("mb13");
    let mut sandbox = MockSandbox::create_and_start(dir, Timeouts::mock(), "sb-stop");
    let (_, _, commit_a) = sandbox.checkpoint_ok(0xac, 0xbc);
    let nydusd_id = sandbox.identity("nydusd");
    let fc_id = sandbox.identity("firecracker");
    let stopped = expect_lifecycle(expect_ok(sandbox.send(OperationBody::Stop)));
    assert_eq!(stopped.state, SandboxState::Stopped);
    assert_eq!(sandbox.backend.tracked_runtime_count(), 0);
    let processes = sandbox.processes();
    assert_eq!(
        find_process(&processes, "nydusd").unwrap().status,
        ProcessStateStatus::Stopped
    );
    assert_eq!(
        find_process(&processes, "firecracker").unwrap().status,
        ProcessStateStatus::Stopped
    );
    sandbox.assert_cleanup(&[nydusd_id, fc_id]);
    let status = sandbox.status();
    assert_eq!(status.state, SandboxState::Stopped);
    assert_eq!(status.last_published.unwrap().commit, commit_a);

    let tree1 = Hash([0x11; 32]);
    let tree2 = Hash([0x22; 32]);
    let commits = seed_cas_store(&sandbox.config.store, "main", &[tree1, tree2]);
    assert_eq!(commits.len(), 2);
    let report = expect_recovery(expect_ok(sandbox.send(OperationBody::Recover)));
    assert_eq!(report.committed_truth, TruthAuthority::Cas);
    assert_eq!(report.head, Some(commits[1]));
    assert!(report.cache_rebuilt);
    assert!(!report.lineage_advanced);
    assert!(!report.fabricated_publication);
    assert_eq!(report.pending, PendingRecoveryOutcome::None);
    assert_eq!(report.checkpoints.len(), 2);
    assert!(report
        .checkpoints
        .iter()
        .any(|checkpoint| checkpoint.commit == commits[1] && checkpoint.tree == tree2));
    assert!(report
        .checkpoints
        .iter()
        .any(|checkpoint| checkpoint.commit == commits[0] && checkpoint.tree == tree1));
    assert_eq!(report.orphaned_commits, vec![commit_a]);
    let status = sandbox.status();
    assert_eq!(status.state, SandboxState::Stopped);
    assert_eq!(status.last_published.unwrap().commit, commits[1]);
    let writer = ObjectStore::new_pack(&sandbox.config.store);
    writer
        .init_layout()
        .expect("writer.lock is free after recover");
    drop(writer);

    drop(sandbox);

    // Kill: immediate cleanup, no new checkpoint request, CAS untouched.
    let dir = TestDir::new("mb14");
    let mut sandbox = MockSandbox::create_and_start(dir, Timeouts::mock(), "sb-kill");
    let (_, _, commit_k) = sandbox.checkpoint_ok(0xad, 0xbd);
    let checkpoints_before = sandbox
        .nydusd_requests()
        .iter()
        .filter(|request| request.path == "/api/v2/agentvfs/checkpoint")
        .count();
    let nydusd_id = sandbox.identity("nydusd");
    let fc_id = sandbox.identity("firecracker");
    let killed = expect_lifecycle(expect_ok(sandbox.send(OperationBody::Kill)));
    assert_eq!(killed.state, SandboxState::Stopped);
    assert_eq!(
        sandbox
            .nydusd_requests()
            .iter()
            .filter(|request| request.path == "/api/v2/agentvfs/checkpoint")
            .count(),
        checkpoints_before
    );
    sandbox.assert_cleanup(&[nydusd_id, fc_id]);
    let status = sandbox.status();
    assert_eq!(status.state, SandboxState::Stopped);
    assert_eq!(status.last_published.unwrap().commit, commit_k);
    let report = expect_recovery(expect_ok(sandbox.send(OperationBody::Recover)));
    assert_eq!(report.committed_truth, TruthAuthority::Cas);
    assert!(report.head.is_none());
    assert!(report.checkpoints.is_empty());
    assert_eq!(report.pending, PendingRecoveryOutcome::None);

    // Runtime lease: a second service on the same state_dir is refused.
    let dir = TestDir::new("mb15");
    let backend = Arc::new(FirecrackerBackend::new());
    let state_dir = dir.join("state");
    let service_backend: Arc<dyn SandboxBackend> = backend.clone();
    let service1 = RuntimeService::open(RuntimeServiceConfig {
        state_dir: state_dir.clone(),
        backend: service_backend.clone(),
    })
    .expect("first runtime acquires lease");
    let second = RuntimeService::open(RuntimeServiceConfig {
        state_dir: state_dir.clone(),
        backend: service_backend,
    });
    match second {
        Err(ProcessError::WriterLeaseHeld { .. }) => {}
        Ok(_) => panic!("second runtime service must be refused"),
        Err(other) => panic!("unexpected open error: {other}"),
    }
    drop(service1);
    let service_backend: Arc<dyn SandboxBackend> = backend;
    let _service2 = RuntimeService::open(RuntimeServiceConfig {
        state_dir: state_dir.clone(),
        backend: service_backend,
    })
    .expect("lease released after first service drop");
    assert!(state_dir.join("runtime.lease").exists());
}

#[test]
fn mock_orphan_cleanup_pid_reuse_writer_lock_and_recover_boundaries() {
    let _guard = serial_guard();

    // Direct backend recover: kills recorded live orphans, never signals a
    // PID-reused identity, cleans stale sockets/FIFO, and reports empty CAS.
    let dir = TestDir::new("mb16");
    let fixture = prepare_mock_sandbox(&dir, &Timeouts::mock());
    let config = fixture.config;
    let slot_dir = dir.join("state").join("sb-orphan");
    fs::create_dir_all(&slot_dir).unwrap();
    fs::create_dir_all(&config.sandbox_dir).unwrap();
    fs::create_dir_all(&config.socket_dir).unwrap();
    let media = sandbox_media_paths(&config);
    let paths = paths_for(&config, &slot_dir);
    ensure_fifo(&media.fifo).unwrap();
    bind_stale_socket(&paths.vhost_socket);
    bind_stale_socket(&paths.nydusd_api_socket);
    bind_stale_socket(&paths.firecracker_api_socket);
    let (_, orphan_id) = spawn_orphan_sleep();
    let record = ProcessStateRecord::new("sb-orphan")
        .with_generation(1)
        .with_process(
            ProcessRecord::new("firecracker", "firecracker", ProcessStateStatus::Running)
                .with_identity(orphan_id)
                .with_socket(paths.firecracker_api_socket.clone()),
        );
    ProcessStateStore::in_dir(&slot_dir)
        .write(&record)
        .expect("write process state");
    let backend = FirecrackerBackend::new();
    let op_id = OperationId::new("rec-orphan").unwrap();
    let sb = handle("sb-orphan", 1);
    let call = BackendCall {
        op_id: &op_id,
        handle: &sb,
        config: &config,
        paths: &paths,
        last_published: None,
        committed_checkpoints: &[],
            parent_store_layers: &[],
    };
    let outcome = backend.recover(&call, None).expect("recover orphans");
    assert_eq!(outcome.cas.branch, "main");
    assert!(outcome.cas.head.is_none());
    assert!(outcome.cas.published.is_empty());
    assert!(outcome.cas.durable_manifests.is_empty());
    assert_eq!(outcome.processes.len(), 1);
    for process in &outcome.processes {
        assert_eq!(process.status, ProcessStateStatus::Stopped);
    }
    assert!(outcome
        .processes
        .iter()
        .any(|process| process.identity == Some(orphan_id)));
    assert!(
        wait_process_gone(&orphan_id, Duration::from_secs(3)),
        "matching orphan was not killed"
    );
    assert!(!paths.vhost_socket.exists());
    assert!(!paths.nydusd_api_socket.exists());
    assert!(!paths.firecracker_api_socket.exists());
    assert!(!media.fifo.exists());

    // A stale record whose PID was reused must never enter group cleanup or
    // signal the unrelated process; recover returns a cleanup error instead.
    let (keep_pid, keep_id) = spawn_orphan_sleep();
    let fake_reused = ProcessIdentity {
        pid: keep_id.pid,
        start_time_ticks: keep_id.start_time_ticks.wrapping_add(123_456),
    };
    let record = ProcessStateRecord::new("sb-orphan")
        .with_generation(1)
        .with_process(
            ProcessRecord::new("nydusd", "nydusd", ProcessStateStatus::Running)
                .with_identity(fake_reused)
                .with_socket(paths.vhost_socket.clone()),
        );
    ProcessStateStore::in_dir(&slot_dir)
        .write(&record)
        .expect("write reused state");
    let reused_op = OperationId::new("rec-reused").unwrap();
    let reused_call = BackendCall {
        op_id: &reused_op,
        handle: &sb,
        config: &config,
        paths: &paths,
        last_published: None,
        committed_checkpoints: &[],
            parent_store_layers: &[],
    };
    let error = backend
        .recover(&reused_call, None)
        .expect_err("reused identity must fail cleanup");
    assert!(
        matches!(error, RuntimeError::InvalidRequest { ref reason } if reason.contains("reused")),
        "expected PID-reuse error, got {error:?}"
    );
    assert!(
        process_is_alive(&keep_id),
        "PID-reused identity was wrongly signalled"
    );
    kill_pid(keep_pid, libc::SIGKILL);
    assert!(wait_process_gone(&keep_id, Duration::from_secs(3)));

    // Recover while another writer holds writer.lock -> WriterLeaseHeld.
    let dir = TestDir::new("mb17");
    let fixture = prepare_mock_sandbox(&dir, &Timeouts::mock());
    let config = fixture.config;
    let slot_dir = dir.join("state").join("sb-lock");
    fs::create_dir_all(&slot_dir).unwrap();
    fs::create_dir_all(&config.store).unwrap();
    let writer = ObjectStore::new_pack(&config.store);
    writer.init_layout().expect("writer acquires writer.lock");
    let paths = paths_for(&config, &slot_dir);
    let op_id = OperationId::new("rec-lock").unwrap();
    let sb = handle("sb-lock", 1);
    let call = BackendCall {
        op_id: &op_id,
        handle: &sb,
        config: &config,
        paths: &paths,
        last_published: None,
        committed_checkpoints: &[],
            parent_store_layers: &[],
    };
    let backend = FirecrackerBackend::new();
    let error = backend
        .recover(&call, None)
        .expect_err("writer lock must block recover");
    assert!(
        matches!(error, RuntimeError::WriterLeaseHeld { .. }),
        "expected WriterLeaseHeld, got {error:?}"
    );
    drop(writer);
    let outcome = backend.recover(&call, None).expect("recover after lock release");
    assert!(outcome.cas.head.is_none());
    assert!(outcome.cas.published.is_empty());

    // Create refuses a second writer before spawning anything.
    let dir = TestDir::new("mb18");
    let fixture = prepare_mock_sandbox(&dir, &Timeouts::mock());
    let config = fixture.config;
    fs::create_dir_all(&config.store).unwrap();
    let writer = ObjectStore::new_pack(&config.store);
    writer.init_layout().expect("writer holds lock");
    let paths = paths_for(&config, &dir.join("state").join("sb-create"));
    let op_id = OperationId::new("create-locked").unwrap();
    let sb = handle("sb-create", 1);
    let call = BackendCall {
        op_id: &op_id,
        handle: &sb,
        config: &config,
        paths: &paths,
        last_published: None,
        committed_checkpoints: &[],
            parent_store_layers: &[],
    };
    let backend = FirecrackerBackend::new();
    let error = backend
        .create(&call)
        .expect_err("second writer must be refused");
    assert!(
        matches!(error, RuntimeError::WriterLeaseHeld { .. }),
        "expected WriterLeaseHeld, got {error:?}"
    );
    assert!(!fixture.media.nydusd_config.exists());
    drop(writer);

    // After the lock is released the same create succeeds; direct kill cleans up.
    let fixture_media = fixture.media.clone();
    let sockets = derived_sockets_checked(&config).unwrap();
    let nydusd_state = Arc::new(Mutex::new(NydusdMockState::new(&config.branch)));
    let cfg_path = fixture_media.nydusd_config.clone();
    let vhost_path = sockets.vhost.clone();
    let api_path = sockets.nydusd_api.clone();
    let state_for_thread = Arc::clone(&nydusd_state);
    let starter = thread::spawn(move || {
        assert!(wait_until(Duration::from_secs(5), || cfg_path.exists()));
        let vhost = BoundSocketFile::bind(&vhost_path).expect("bind vhost");
        let api = MockHttpServer::start(&api_path, move |request| {
            handle_nydusd(&state_for_thread, request)
        })
        .expect("start mock api");
        (vhost, api)
    });
    let outcome = backend.create(&call).expect("create after lock release");
    let nydusd_identity = outcome.processes[0].identity.expect("nydusd identity");
    assert!(process_is_alive(&nydusd_identity));
    let (vhost, api_server) = starter.join().expect("starter thread");
    let stop_op = OperationId::new("kill-direct").unwrap();
    let stop_call = BackendCall {
        op_id: &stop_op,
        handle: &sb,
        config: &config,
        paths: &paths,
        last_published: None,
        committed_checkpoints: &[],
            parent_store_layers: &[],
    };
    let killed = backend.kill(&stop_call).expect("kill created sandbox");
    assert_eq!(killed.processes.len(), 1);
    assert_eq!(killed.processes[0].status, ProcessStateStatus::Stopped);
    assert!(wait_process_gone(&nydusd_identity, Duration::from_secs(3)));
    assert_eq!(backend.tracked_runtime_count(), 0);
    drop(vhost);
    drop(api_server);

    // Recover rebuilds CasTruth from the read-only store chain (head-first,
    // both commits, trees intact) without touching writer.lock.
    let dir = TestDir::new("mb19");
    let fixture = prepare_mock_sandbox(&dir, &Timeouts::mock());
    let config = fixture.config;
    let tree1 = Hash([0x31; 32]);
    let tree2 = Hash([0x32; 32]);
    let commits = seed_cas_store(&config.store, "main", &[tree1, tree2]);
    let slot_dir = dir.join("state").join("sb-truth");
    fs::create_dir_all(&slot_dir).unwrap();
    let paths = paths_for(&config, &slot_dir);
    let op_id = OperationId::new("rec-truth").unwrap();
    let sb = handle("sb-truth", 1);
    let call = BackendCall {
        op_id: &op_id,
        handle: &sb,
        config: &config,
        paths: &paths,
        last_published: None,
        committed_checkpoints: &[],
            parent_store_layers: &[],
    };
    let backend = FirecrackerBackend::new();
    let outcome = backend.recover(&call, None).expect("recover cas truth");
    assert_eq!(outcome.cas.branch, "main");
    assert_eq!(outcome.cas.head, Some(commits[1]));
    assert_eq!(outcome.cas.published.len(), 2);
    assert_eq!(outcome.cas.published[0].commit, commits[1]);
    assert_eq!(outcome.cas.published[0].tree, tree2);
    assert_eq!(outcome.cas.published[1].commit, commits[0]);
    assert_eq!(outcome.cas.published[1].tree, tree1);
    assert!(outcome.cas.published[0].manifest.is_none());
    assert!(outcome.cas.durable_manifests.is_empty());
    let writer = ObjectStore::new_pack(&config.store);
    writer
        .init_layout()
        .expect("recover did not retain writer.lock");
    drop(writer);
}

#[test]
fn mock_direct_stop_and_kill_clean_recorded_orphans() {
    let _guard = serial_guard();

    let dir = TestDir::new("mb20");
    let fixture = prepare_mock_sandbox(&dir, &Timeouts::mock());
    let config = fixture.config;
    let slot_dir = dir.join("state").join("sb-stop-orphan");
    fs::create_dir_all(&slot_dir).unwrap();
    fs::create_dir_all(&config.sandbox_dir).unwrap();
    fs::create_dir_all(&config.socket_dir).unwrap();
    let media = sandbox_media_paths(&config);
    let paths = paths_for(&config, &slot_dir);
    ensure_fifo(&media.fifo).unwrap();
    bind_stale_socket(&paths.vhost_socket);
    bind_stale_socket(&paths.nydusd_api_socket);
    let (_, orphan_id) = spawn_orphan_sleep();
    let record = ProcessStateRecord::new("sb-stop-orphan")
        .with_generation(1)
        .with_process(
            ProcessRecord::new("nydusd", "nydusd", ProcessStateStatus::Running)
                .with_identity(orphan_id)
                .with_socket(paths.vhost_socket.clone()),
        );
    ProcessStateStore::in_dir(&slot_dir)
        .write(&record)
        .expect("write orphan state");
    let backend = FirecrackerBackend::new();
    let op_id = OperationId::new("stop-orphan").unwrap();
    let sb = handle("sb-stop-orphan", 1);
    let call = BackendCall {
        op_id: &op_id,
        handle: &sb,
        config: &config,
        paths: &paths,
        last_published: None,
        committed_checkpoints: &[],
            parent_store_layers: &[],
    };
    let stopped = backend.stop(&call).expect("stop orphan");
    assert_eq!(stopped.processes.len(), 1);
    assert_eq!(stopped.processes[0].status, ProcessStateStatus::Stopped);
    assert!(wait_process_gone(&orphan_id, Duration::from_secs(3)));
    assert!(!paths.vhost_socket.exists());
    assert!(!paths.nydusd_api_socket.exists());
    assert!(!media.fifo.exists());

    let dir = TestDir::new("mb21");
    let fixture = prepare_mock_sandbox(&dir, &Timeouts::mock());
    let config = fixture.config;
    let slot_dir = dir.join("state").join("sb-kill-orphan");
    fs::create_dir_all(&slot_dir).unwrap();
    fs::create_dir_all(&config.sandbox_dir).unwrap();
    fs::create_dir_all(&config.socket_dir).unwrap();
    let media = sandbox_media_paths(&config);
    let paths = paths_for(&config, &slot_dir);
    ensure_fifo(&media.fifo).unwrap();
    bind_stale_socket(&paths.firecracker_api_socket);
    let (_, kill_id) = spawn_orphan_sleep();
    let record = ProcessStateRecord::new("sb-kill-orphan")
        .with_generation(1)
        .with_process(
            ProcessRecord::new("firecracker", "firecracker", ProcessStateStatus::Running)
                .with_identity(kill_id)
                .with_socket(paths.firecracker_api_socket.clone()),
        );
    ProcessStateStore::in_dir(&slot_dir)
        .write(&record)
        .expect("write orphan state");
    let op_id = OperationId::new("kill-orphan").unwrap();
    let sb = handle("sb-kill-orphan", 1);
    let call = BackendCall {
        op_id: &op_id,
        handle: &sb,
        config: &config,
        paths: &paths,
        last_published: None,
        committed_checkpoints: &[],
            parent_store_layers: &[],
    };
    let killed = backend.kill(&call).expect("kill orphans");
    assert_eq!(killed.processes.len(), 1);
    assert_eq!(killed.processes[0].status, ProcessStateStatus::Stopped);
    assert!(wait_process_gone(&kill_id, Duration::from_secs(3)));
    assert!(!paths.firecracker_api_socket.exists());
    assert!(!media.fifo.exists());

    // A PID-reused record makes kill return a cleanup error without
    // signalling the unrelated process.
    let (keep_pid, keep_id) = spawn_orphan_sleep();
    let fake_reused = ProcessIdentity {
        pid: keep_id.pid,
        start_time_ticks: keep_id.start_time_ticks.wrapping_add(777),
    };
    let record = ProcessStateRecord::new("sb-kill-orphan")
        .with_generation(1)
        .with_process(
            ProcessRecord::new("nydusd", "nydusd", ProcessStateStatus::Running)
                .with_identity(fake_reused)
                .with_socket(paths.vhost_socket.clone()),
        );
    ProcessStateStore::in_dir(&slot_dir)
        .write(&record)
        .expect("write reused state");
    let reused_op = OperationId::new("kill-reused").unwrap();
    let reused_call = BackendCall {
        op_id: &reused_op,
        handle: &sb,
        config: &config,
        paths: &paths,
        last_published: None,
        committed_checkpoints: &[],
            parent_store_layers: &[],
    };
    let error = backend
        .kill(&reused_call)
        .expect_err("reused identity must fail cleanup");
    assert!(
        matches!(error, RuntimeError::InvalidRequest { ref reason } if reason.contains("reused")),
        "expected PID-reuse error, got {error:?}"
    );
    assert!(
        process_is_alive(&keep_id),
        "PID-reused identity was signalled"
    );
    kill_pid(keep_pid, libc::SIGKILL);
    assert!(wait_process_gone(&keep_id, Duration::from_secs(3)));
}

struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn spawn(mut command: Command) -> Self {
        Self {
            child: Some(command.spawn().expect("spawn agentvfs-sandbox")),
        }
    }

    fn signal(&self, signal: i32) {
        if let Some(child) = &self.child {
            kill_pid(child.id(), signal);
        }
    }

    fn wait_exit(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(child) = self.child.as_mut() {
                if let Some(status) = child.try_wait().expect("try_wait") {
                    return Some(status);
                }
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn serve_binary_wires_fc_backend_end_to_end() {
    let _guard = serial_guard();
    let dir = TestDir::new("mb22");
    let timeouts = Timeouts::mock();
    let fixture = prepare_mock_sandbox(&dir, &timeouts);
    let sockets = derived_sockets_checked(&fixture.config).unwrap();
    let nydusd_state = Arc::new(Mutex::new(NydusdMockState::new(&fixture.config.branch)));
    let cfg_path = fixture.media.nydusd_config.clone();
    let vhost_path = sockets.vhost.clone();
    let api_path = sockets.nydusd_api.clone();
    let state_for_thread = Arc::clone(&nydusd_state);
    let starter = thread::spawn(move || {
        assert!(wait_until(Duration::from_secs(5), || cfg_path.exists()));
        let vhost = BoundSocketFile::bind(&vhost_path).expect("bind vhost");
        let api = MockHttpServer::start(&api_path, move |request| {
            handle_nydusd(&state_for_thread, request)
        })
        .expect("start mock api");
        (vhost, api)
    });
    let control_socket = dir.join("c.sock");
    let state_dir = fixture.state_dir.clone();
    let mut command = Command::new(env!("CARGO_BIN_EXE_agentvfs-sandbox"));
    command
        .arg("serve")
        .arg("--socket")
        .arg(&control_socket)
        .arg("--state-dir")
        .arg(&state_dir)
        .args(["--workers", "2", "--backend", "fc"])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = ChildGuard::spawn(command);
    assert!(
        wait_until(Duration::from_secs(5), || {
            probe_unix_socket(&control_socket).ok() == Some(SocketProbe::Live)
        }),
        "agentvfs-sandbox serve did not bind control socket"
    );
    let sb = handle("sb-bin-fc", 1);
    let create_line =
        serde_json::to_string(&create_request("bin-create", &sb, &fixture.config)).unwrap();
    let create_response: Value =
        serde_json::from_str(&one_shot_line(&control_socket, &create_line).expect("create"))
            .expect("create response JSON");
    assert_eq!(create_response["status"], json!("ok"));
    assert_eq!(create_response["receipt"]["kind"], json!("lifecycle"));
    assert_eq!(create_response["receipt"]["operation"], json!("create"));
    assert_eq!(create_response["receipt"]["state"], json!("preparing"));

    let (vhost, api_server) = starter.join().expect("starter thread");
    let fc_state = Arc::new(Mutex::new(FcMockState::default()));
    let fc_for_server = Arc::clone(&fc_state);
    let _fc_server = MockHttpServer::start(&sockets.firecracker_api, move |request| {
        handle_fc(&fc_for_server, request)
    })
    .expect("start mock fc api");

    let start_line =
        serde_json::to_string(&request("bin-start", &sb, OperationBody::Start)).unwrap();
    let start_response: Value =
        serde_json::from_str(&one_shot_line(&control_socket, &start_line).expect("start"))
            .expect("start response JSON");
    assert_eq!(start_response["status"], json!("ok"));
    assert_eq!(start_response["receipt"]["state"], json!("running"));

    let status_line =
        serde_json::to_string(&request("bin-status", &sb, OperationBody::Status)).unwrap();
    let status_response: Value =
        serde_json::from_str(&one_shot_line(&control_socket, &status_line).expect("status"))
            .expect("status response JSON");
    assert_eq!(status_response["status"], json!("ok"));
    assert_eq!(status_response["receipt"]["kind"], json!("status"));
    assert_eq!(status_response["receipt"]["state"], json!("running"));
    assert_eq!(status_response["receipt"]["capture_mode"], json!("fs_only"));

    let processes = state_processes(&fixture.state_dir);
    let nydusd_id = find_process(&processes, "nydusd")
        .unwrap()
        .identity
        .unwrap();
    let fc_id = find_process(&processes, "firecracker")
        .unwrap()
        .identity
        .unwrap();
    assert!(process_is_alive(&nydusd_id));
    assert!(process_is_alive(&fc_id));

    let kill_line = serde_json::to_string(&request("bin-kill", &sb, OperationBody::Kill)).unwrap();
    let kill_response: Value =
        serde_json::from_str(&one_shot_line(&control_socket, &kill_line).expect("kill"))
            .expect("kill response JSON");
    assert_eq!(kill_response["status"], json!("ok"));
    assert_eq!(kill_response["receipt"]["state"], json!("stopped"));
    assert!(wait_process_gone(&nydusd_id, Duration::from_secs(3)));
    assert!(wait_process_gone(&fc_id, Duration::from_secs(3)));
    assert!(!sockets.vhost.exists());
    assert!(!sockets.nydusd_api.exists());
    assert!(!sockets.firecracker_api.exists());
    assert!(!fixture.media.fifo.exists());

    child.signal(libc::SIGTERM);
    let exit = child.wait_exit(Duration::from_secs(5)).expect("serve exit");
    assert!(exit.success(), "serve exit status {exit:?}");
    assert!(
        !control_socket.exists(),
        "control socket not unlinked on shutdown"
    );
    drop(vhost);
    drop(api_server);
}

fn child_pids() -> Vec<u32> {
    let pid = std::process::id();
    fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|token| token.parse::<u32>().ok())
        .collect()
}

#[test]
fn mock_service_merges_spawned_identities_before_readiness() {
    let _guard = serial_guard();
    let dir = TestDir::new("mb23");
    let timeouts = Timeouts::mock();
    let fixture = prepare_mock_sandbox(&dir, &timeouts);
    let config = fixture.config;
    let media = fixture.media.clone();
    let sockets = derived_sockets_checked(&config).unwrap();
    let state_dir = fixture.state_dir;
    let nydusd_state = Arc::new(Mutex::new(NydusdMockState::new(&config.branch)));
    let create_gate = Arc::new(AtomicBool::new(false));
    let cfg_path = media.nydusd_config.clone();
    let vhost_path = sockets.vhost.clone();
    let api_path = sockets.nydusd_api.clone();
    let state_for_thread = Arc::clone(&nydusd_state);
    let gate_for_thread = Arc::clone(&create_gate);
    let starter = thread::spawn(move || {
        assert!(wait_until(Duration::from_secs(5), || cfg_path.exists()));
        let vhost = BoundSocketFile::bind(&vhost_path).expect("bind vhost");
        let api = MockHttpServer::start(&api_path, move |request| {
            if request.method == "GET"
                && request.path == "/api/v2/agentvfs/status"
                && !gate_for_thread.load(Ordering::SeqCst)
            {
                MockReply::status(503, "{}".to_string())
            } else {
                handle_nydusd(&state_for_thread, request)
            }
        })
        .expect("start gated mock api");
        (vhost, api)
    });
    let backend = Arc::new(FirecrackerBackend::new());
    let service_backend: Arc<dyn SandboxBackend> = backend.clone();
    let service = Arc::new(
        RuntimeService::open(RuntimeServiceConfig {
            state_dir: state_dir.clone(),
            backend: service_backend,
        })
        .unwrap(),
    );
    let sandbox = handle("sb-merge", 1);
    let digest = blake3::hash("sb-merge".as_bytes()).to_hex();
    let slot_dir = state_dir.join(format!("sb-{}-1", &digest.as_str()[..24]));
    let state_file = slot_dir.join("process-state.json");

    let worker_service = Arc::clone(&service);
    let worker_sb = sandbox.clone();
    let worker_config = config.clone();
    let create_worker = thread::spawn(move || {
        worker_service.handle_request(create_request("merge-create", &worker_sb, &worker_config))
    });
    assert!(
        wait_until(Duration::from_secs(3), || {
            ProcessStateStore::new(state_file.clone())
                .read()
                .ok()
                .flatten()
                .map(|record| {
                    record
                        .processes
                        .iter()
                        .any(|process| process.role == "nydusd")
                })
                .unwrap_or(false)
        }),
        "backend did not merge the nydusd ProcessRecord before readiness"
    );
    let record = ProcessStateStore::new(state_file.clone())
        .read()
        .unwrap()
        .unwrap();
    let cache = record.cache.clone().expect("transition cache preserved");
    assert_eq!(cache["state"], json!("preparing"));
    assert!(cache["config"].is_object());
    let nydusd_record = record
        .processes
        .iter()
        .find(|process| process.role == "nydusd")
        .expect("nydusd process record");
    assert_eq!(nydusd_record.status, ProcessStateStatus::Starting);
    let nydusd_id = nydusd_record.identity.expect("nydusd identity");
    assert!(process_is_alive(&nydusd_id));
    create_gate.store(true, Ordering::SeqCst);
    let created = expect_lifecycle(expect_ok(create_worker.join().expect("create joins")));
    assert_eq!(created.state, SandboxState::Preparing);
    let (vhost, api_server) = starter.join().expect("starter joins");
    let record = ProcessStateStore::new(state_file.clone())
        .read()
        .unwrap()
        .unwrap();
    assert_eq!(
        record
            .processes
            .iter()
            .find(|process| process.role == "nydusd")
            .unwrap()
            .status,
        ProcessStateStatus::Running
    );

    // Start: the firecracker ProcessRecord is merged immediately after
    // spawn, before the FC API configuration/readiness completes.
    let fc_state = Arc::new(Mutex::new(FcMockState::default()));
    let start_gate = Arc::new(AtomicBool::new(false));
    let fc_state_for_thread = Arc::clone(&fc_state);
    let gate_for_thread = Arc::clone(&start_gate);
    let fc_server = MockHttpServer::start(&sockets.firecracker_api, move |request| {
        if request.method == "PUT"
            && request.path == "/machine-config"
            && !gate_for_thread.load(Ordering::SeqCst)
        {
            let deadline = Instant::now() + Duration::from_secs(4);
            while !gate_for_thread.load(Ordering::SeqCst) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
        }
        handle_fc(&fc_state_for_thread, request)
    })
    .expect("start gated mock fc");
    let worker_service = Arc::clone(&service);
    let worker_sb = sandbox.clone();
    let start_worker = thread::spawn(move || {
        worker_service.handle_request(request("merge-start", &worker_sb, OperationBody::Start))
    });
    assert!(
        wait_until(Duration::from_secs(3), || {
            ProcessStateStore::new(state_file.clone())
                .read()
                .ok()
                .flatten()
                .map(|record| {
                    record
                        .processes
                        .iter()
                        .any(|process| process.role == "firecracker")
                })
                .unwrap_or(false)
        }),
        "backend did not merge the firecracker ProcessRecord before readiness"
    );
    let record = ProcessStateStore::new(state_file.clone())
        .read()
        .unwrap()
        .unwrap();
    let cache = record.cache.clone().expect("prepare cache preserved");
    assert_eq!(cache["state"], json!("preparing"));
    assert!(cache["config"].is_object());
    let nydusd_record = record
        .processes
        .iter()
        .find(|process| process.role == "nydusd")
        .unwrap();
    let fc_record = record
        .processes
        .iter()
        .find(|process| process.role == "firecracker")
        .expect("firecracker record");
    assert_eq!(nydusd_record.status, ProcessStateStatus::Running);
    assert_eq!(fc_record.status, ProcessStateStatus::Starting);
    let fc_id = fc_record.identity.expect("firecracker identity");
    assert!(process_is_alive(&fc_id));
    assert!(process_is_alive(&nydusd_id));
    start_gate.store(true, Ordering::SeqCst);
    let started = expect_lifecycle(expect_ok(start_worker.join().expect("start joins")));
    assert_eq!(started.state, SandboxState::Running);
    let record = ProcessStateStore::new(state_file.clone())
        .read()
        .unwrap()
        .unwrap();
    assert_eq!(record.processes.len(), 2);
    assert!(record
        .processes
        .iter()
        .all(|process| process.status == ProcessStateStatus::Running));
    let killed = expect_lifecycle(expect_ok(service.handle_request(request(
        "merge-kill",
        &sandbox,
        OperationBody::Kill,
    ))));
    assert_eq!(killed.state, SandboxState::Stopped);
    assert!(wait_process_gone(&nydusd_id, Duration::from_secs(3)));
    assert!(wait_process_gone(&fc_id, Duration::from_secs(3)));
    drop(fc_server);
    drop(api_server);
    drop(vhost);
}

#[test]
fn mock_spawn_merge_persistence_failure_cleans_spawned_process() {
    let _guard = serial_guard();
    let dir = TestDir::new("mb24");
    let fixture = prepare_mock_sandbox(&dir, &Timeouts::mock());
    let config = fixture.config;
    let paths = paths_for(&config, &dir.join("state").join("sb-mergefail"));
    fs::create_dir_all(&paths.state_dir).unwrap();
    // A directory at process-state.json makes the post-spawn merge read fail.
    fs::create_dir_all(paths.state_dir.join("process-state.json")).unwrap();
    let backend = FirecrackerBackend::new();
    let op_id = OperationId::new("merge-fail").unwrap();
    let sb = handle("sb-mergefail", 1);
    let call = BackendCall {
        op_id: &op_id,
        handle: &sb,
        config: &config,
        paths: &paths,
        last_published: None,
        committed_checkpoints: &[],
            parent_store_layers: &[],
    };
    let children_before = child_pids();
    let error = backend
        .create(&call)
        .expect_err("merge persistence failure must fail create");
    assert!(
        matches!(error, RuntimeError::InvalidRequest { .. }),
        "expected InvalidRequest, got {error:?}"
    );
    assert_eq!(
        child_pids(),
        children_before,
        "spawned nydusd leaked after merge persistence failure"
    );
    assert!(wait_until(Duration::from_secs(2), || {
        child_pids() == children_before
    }));
    assert!(!paths.vhost_socket.exists());
    assert!(!paths.nydusd_api_socket.exists());
    assert!(!paths.firecracker_api_socket.exists());
    assert_eq!(backend.tracked_runtime_count(), 0);
}

#[test]
fn mock_live_checkpoint_quiesce_failure_fences_before_pause() {
    let _guard = serial_guard();
    let dir = TestDir::new("mb25");
    let mut timeouts = Timeouts::mock();
    timeouts.quiesce_ms = 250;
    let mut sandbox = MockSandbox::create_and_start_live(dir, timeouts, "sb-quiesce-fail");
    let fc_id = sandbox.identity("firecracker");
    let nydusd_id = sandbox.identity("nydusd");
    sandbox.set_fc_mode("drain-no-ack");
    let started = Instant::now();
    let error = expect_error(sandbox.send(OperationBody::Checkpoint));
    match &error {
        RuntimeError::GuestQuiesceFailed { detail } => {
            assert!(detail.contains("RBDRAIN_SYNCED"), "{detail}");
        }
        other => panic!("expected GuestQuiesceFailed, got {other:?}"),
    }
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "quiesce timeout took {:?}",
        started.elapsed()
    );
    assert!(
        sandbox.patches().is_empty(),
        "checkpoint quiesce failure must not pause FC: {:?}",
        sandbox.patches()
    );
    let status = sandbox.status();
    assert_eq!(status.state, SandboxState::Failed);
    assert!(status.pending.is_none());
    assert!(wait_process_gone(&fc_id, Duration::from_secs(3)));
    assert!(wait_process_gone(&nydusd_id, Duration::from_secs(3)));
    for path in [
        &sandbox.sockets.vhost,
        &sandbox.sockets.nydusd_api,
        &sandbox.sockets.firecracker_api,
    ] {
        assert!(!path.exists(), "socket leaked: {}", path.display());
    }
    assert!(!sandbox.media.fifo.exists());
    expect_lifecycle(expect_ok(sandbox.send(OperationBody::Kill)));
    sandbox.assert_cleanup(&[nydusd_id, fc_id]);
    assert_eq!(sandbox.backend.tracked_runtime_count(), 0);
}

#[test]
fn mock_live_checkpoint_lost_pause_response_resumes_and_releases_guest() {
    let _guard = serial_guard();
    let dir = TestDir::new("mb26");
    let mut sandbox = MockSandbox::create_and_start_live(dir, Timeouts::mock(), "sb-drop-pause");
    let fc_id = sandbox.identity("firecracker");
    let nydusd_id = sandbox.identity("nydusd");
    lock(&sandbox.fc_state).drop_pause_once = true;
    let error = expect_error(sandbox.send(OperationBody::Checkpoint));
    match &error {
        RuntimeError::InvalidRequest { reason } => {
            assert!(reason.contains("firecracker-pause"), "{reason}");
        }
        other => panic!("expected InvalidRequest, got {other:?}"),
    }
    assert_eq!(sandbox.patches(), vec!["Paused", "Resumed"]);
    let status = sandbox.status();
    assert_eq!(status.state, SandboxState::Running);
    assert!(status.pending.is_none());
    let guest_log = fs::read_to_string(sandbox.guest_log()).unwrap_or_default();
    assert!(
        guest_log.contains("RBDRAIN_SYNCED seq=700000001"),
        "checkpoint DRAIN ack missing: {guest_log}"
    );
    assert!(
        guest_log.contains("GO_ACK seq=700000001"),
        "guest was not released after lost pause response: {guest_log}"
    );
    assert!(!guest_log.contains("RBDRAIN_WATCHDOG"), "{guest_log}");
    let mut scanner = sandbox.guest_scanner();
    guest_ping(&sandbox.media.fifo, &mut scanner, Duration::from_secs(3));
    expect_lifecycle(expect_ok(sandbox.send(OperationBody::Kill)));
    sandbox.assert_cleanup(&[nydusd_id, fc_id]);
}

#[test]
fn mock_live_checkpoint_lost_pause_and_resume_failure_tears_down() {
    let _guard = serial_guard();
    let dir = TestDir::new("mb27");
    let mut sandbox =
        MockSandbox::create_and_start_live(dir, Timeouts::mock(), "sb-drop-pause-kill");
    let fc_id = sandbox.identity("firecracker");
    let nydusd_id = sandbox.identity("nydusd");
    {
        let mut state = lock(&sandbox.fc_state);
        state.drop_pause_once = true;
        state.fail_resume_status = Some(500);
    }
    let error = expect_error(sandbox.send(OperationBody::Checkpoint));
    match &error {
        RuntimeError::InvalidRequest { reason } => {
            assert!(reason.contains("firecracker-pause"), "{reason}");
        }
        other => panic!("expected InvalidRequest, got {other:?}"),
    }
    assert_eq!(sandbox.patches(), vec!["Paused", "Resumed"]);
    let status = sandbox.status();
    assert_eq!(status.state, SandboxState::Failed);
    assert!(status.pending.is_none());
    assert!(wait_process_gone(&fc_id, Duration::from_secs(3)));
    assert!(wait_process_gone(&nydusd_id, Duration::from_secs(3)));
    for path in [
        &sandbox.sockets.vhost,
        &sandbox.sockets.nydusd_api,
        &sandbox.sockets.firecracker_api,
    ] {
        assert!(!path.exists(), "socket leaked: {}", path.display());
    }
    assert!(!sandbox.media.fifo.exists());
    expect_lifecycle(expect_ok(sandbox.send(OperationBody::Kill)));
    sandbox.assert_cleanup(&[nydusd_id, fc_id]);
    assert_eq!(sandbox.backend.tracked_runtime_count(), 0);
}

#[test]
fn mock_live_checkpoint_lost_pause_and_go_failure_tears_down() {
    let _guard = serial_guard();
    let dir = TestDir::new("mb28");
    let mut sandbox =
        MockSandbox::create_and_start_live(dir, Timeouts::mock(), "sb-drop-pause-go-bad");
    let fc_id = sandbox.identity("firecracker");
    let nydusd_id = sandbox.identity("nydusd");
    sandbox.set_fc_mode("go-bad");
    lock(&sandbox.fc_state).drop_pause_once = true;
    let error = expect_error(sandbox.send(OperationBody::Checkpoint));
    match &error {
        RuntimeError::InvalidRequest { reason } => {
            assert!(reason.contains("firecracker-pause"), "{reason}");
        }
        other => panic!("expected InvalidRequest, got {other:?}"),
    }
    assert_eq!(sandbox.patches(), vec!["Paused", "Resumed"]);
    let status = sandbox.status();
    assert_eq!(status.state, SandboxState::Failed);
    assert!(status.pending.is_none());
    let guest_log = fs::read_to_string(sandbox.guest_log()).unwrap_or_default();
    assert!(
        guest_log.contains("GO_BAD seq=700000001"),
        "guest GO failure missing: {guest_log}"
    );
    assert!(wait_process_gone(&fc_id, Duration::from_secs(3)));
    assert!(wait_process_gone(&nydusd_id, Duration::from_secs(3)));
    for path in [
        &sandbox.sockets.vhost,
        &sandbox.sockets.nydusd_api,
        &sandbox.sockets.firecracker_api,
    ] {
        assert!(!path.exists(), "socket leaked: {}", path.display());
    }
    assert!(!sandbox.media.fifo.exists());
    expect_lifecycle(expect_ok(sandbox.send(OperationBody::Kill)));
    sandbox.assert_cleanup(&[nydusd_id, fc_id]);
    assert_eq!(sandbox.backend.tracked_runtime_count(), 0);
}
