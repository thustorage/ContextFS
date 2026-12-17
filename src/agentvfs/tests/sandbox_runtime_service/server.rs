use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use agentvfs::sandbox_runtime::sandbox_runtime_service::{
    one_shot_line, one_shot_request, RuntimeServer, RuntimeServerConfig, RuntimeService,
    RuntimeServiceConfig, MAX_CONTROL_LINE_BYTES,
};
use agentvfs::sandbox_runtime::{OperationBody, SandboxState, MAX_UNIX_SOCKET_PATH_BYTES};
use agentvfs::sandbox_runtime_process::{probe_unix_socket, ProcessError, SocketProbe};
use serde_json::{json, Value};

use crate::common::{
    create_request, expect_checkpoint, expect_lifecycle, expect_ok, expect_status, fs_only_config,
    handle, request, serial_guard, wait_until, CallKind, TestBackend, TestDir,
};

fn open_service(dir: &TestDir, backend: Arc<TestBackend>) -> Arc<RuntimeService> {
    Arc::new(
        RuntimeService::open(RuntimeServiceConfig {
            state_dir: dir.join("state"),
            backend,
        })
        .expect("open runtime service"),
    )
}

fn send_raw(socket: &Path, bytes: &[u8]) -> String {
    let mut stream = UnixStream::connect(socket).expect("connect control socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let _ = stream.write_all(bytes);
    let _ = stream.flush();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).expect("read response");
    String::from_utf8(response).expect("response UTF-8")
}

fn parse_line_response(text: &str) -> Value {
    serde_json::from_str(text.trim_end_matches(['\n', '\r']))
        .unwrap_or_else(|error| panic!("invalid response JSON {text:?}: {error}"))
}

#[derive(Debug, PartialEq, Eq)]
struct ProcessSnapshot {
    fds: Vec<String>,
    threads: usize,
    eventfds: usize,
}

fn snapshot_process() -> ProcessSnapshot {
    let mut fds = Vec::new();
    for entry in std::fs::read_dir("/proc/self/fd").expect("read /proc/self/fd") {
        let entry = entry.expect("fd entry");
        if let Ok(target) = std::fs::read_link(entry.path()) {
            fds.push(target.to_string_lossy().to_string());
        }
    }
    fds.sort();
    let status = std::fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
    let threads = status
        .lines()
        .find_map(|line| line.strip_prefix("Threads:"))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .expect("Threads line");
    let eventfds = fds
        .iter()
        .filter(|target| target.contains("eventfd"))
        .count();
    ProcessSnapshot {
        fds,
        threads,
        eventfds,
    }
}

#[test]
fn server_binds_0600_one_shot_serves_and_shutdown_unlinks_socket() {
    let _guard = serial_guard();
    let dir = TestDir::new("srv");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let socket = dir.join("c.sock");
    let server = RuntimeServer::bind(RuntimeServerConfig::new(&socket, 2), service).expect("bind");
    assert_eq!(
        std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(probe_unix_socket(&socket).unwrap(), SocketProbe::Live);
    let flag = server.shutdown_flag();
    let handle = thread::spawn(move || server.serve());

    let sb = handle_sandbox("sb-srv");
    let response = one_shot_request(&socket, &create_request("srv-create", &sb, &config))
        .expect("create one-shot");
    let created = expect_lifecycle(expect_ok(response));
    assert_eq!(created.state, SandboxState::Preparing);
    let response = one_shot_request(&socket, &request("srv-start", &sb, OperationBody::Start))
        .expect("start one-shot");
    assert_eq!(
        expect_lifecycle(expect_ok(response)).state,
        SandboxState::Running
    );
    let response = one_shot_request(
        &socket,
        &request("srv-checkpoint", &sb, OperationBody::Checkpoint),
    )
    .expect("checkpoint one-shot");
    let checkpoint = expect_checkpoint(expect_ok(response));
    checkpoint
        .validate(agentvfs::sandbox_runtime::CaptureMode::FsOnly)
        .unwrap();
    let response = one_shot_request(&socket, &request("srv-status", &sb, OperationBody::Status))
        .expect("status one-shot");
    let status = expect_status(expect_ok(response));
    assert_eq!(status.state, SandboxState::Running);
    assert_eq!(
        status.last_published.unwrap().commit,
        checkpoint.commit.unwrap()
    );

    let malformed = one_shot_line(&socket, "{").expect("malformed line response");
    let value = parse_line_response(&malformed);
    assert_eq!(value["status"], json!("error"));
    assert_eq!(value["error"]["kind"], json!("invalid_request"));
    assert_eq!(value["op_id"], json!("invalid-request"));

    flag.signal();
    handle
        .join()
        .expect("serve thread joins")
        .expect("serve ok");
    assert_eq!(probe_unix_socket(&socket).unwrap(), SocketProbe::Absent);
    assert!(!socket.exists());
    let error = one_shot_line(&socket, "{}").unwrap_err();
    assert!(matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
    ));
    assert_eq!(backend.call_count(CallKind::Create), 1);
    assert_eq!(backend.call_count(CallKind::Checkpoint), 1);
}

fn handle_sandbox(id: &str) -> agentvfs::sandbox_runtime::SandboxHandle {
    handle(id, 1)
}

#[test]
fn stale_socket_is_replaced_and_live_or_non_socket_paths_are_refused() {
    let _guard = serial_guard();
    let dir = TestDir::new("stale");
    let socket = dir.join("c.sock");

    // A dropped listener leaves a stale socket file behind.
    {
        let _listener = UnixListener::bind(&socket).unwrap();
    }
    assert_eq!(probe_unix_socket(&socket).unwrap(), SocketProbe::Stale);

    let service1 = open_service(&dir, Arc::new(TestBackend::new()));
    let server1 = RuntimeServer::bind(RuntimeServerConfig::new(&socket, 1), service1)
        .expect("stale socket is cleared and rebound");
    assert_eq!(
        std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let flag = server1.shutdown_flag();
    let serve_thread = thread::spawn(move || server1.serve());
    assert_eq!(probe_unix_socket(&socket).unwrap(), SocketProbe::Live);

    let second_dir = TestDir::new("live");
    let service2 = open_service(&second_dir, Arc::new(TestBackend::new()));
    let error = RuntimeServer::bind(RuntimeServerConfig::new(&socket, 1), service2)
        .err()
        .expect("live socket must be refused");
    assert!(
        matches!(error, ProcessError::SocketLive { .. }),
        "unexpected error: {error:?}"
    );

    flag.signal();
    serve_thread.join().unwrap().unwrap();
    assert_eq!(probe_unix_socket(&socket).unwrap(), SocketProbe::Absent);

    let regular = dir.join("plain");
    std::fs::write(&regular, b"not a socket").unwrap();
    let service3 = open_service(&second_dir, Arc::new(TestBackend::new()));
    let error = RuntimeServer::bind(RuntimeServerConfig::new(&regular, 1), service3)
        .err()
        .expect("non-socket path must be refused");
    assert!(
        matches!(error, ProcessError::SocketNotSocket { .. }),
        "unexpected error: {error:?}"
    );

    let too_long = dir.join(&"x".repeat(MAX_UNIX_SOCKET_PATH_BYTES));
    let service4 = open_service(&second_dir, Arc::new(TestBackend::new()));
    let error = RuntimeServer::bind(RuntimeServerConfig::new(too_long, 1), service4)
        .err()
        .expect("oversized socket path must be refused");
    assert!(
        matches!(
            error,
            ProcessError::SocketPathInvalid { .. } | ProcessError::SocketPathTooLong { .. }
        ),
        "unexpected error: {error:?}"
    );
    let service5 = open_service(&second_dir, Arc::new(TestBackend::new()));
    let error = RuntimeServer::bind(RuntimeServerConfig::new(dir.join("zero.sock"), 0), service5)
        .err()
        .expect("zero workers must be refused");
    assert!(
        matches!(error, ProcessError::InvalidSpec { .. }),
        "unexpected error: {error:?}"
    );
}

#[test]
fn fixed_worker_pool_serves_other_sandboxes_and_does_not_leak_threads_or_fds() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("pool");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let socket = dir.join("c.sock");

    let server = RuntimeServer::bind(RuntimeServerConfig::new(&socket, 2), service).expect("bind");
    let flag = server.shutdown_flag();
    let serve_thread = thread::spawn(move || server.serve());
    assert!(wait_until(Duration::from_secs(3), || {
        probe_unix_socket(&socket).unwrap() == SocketProbe::Live
    }));

    let sb_a = handle("sb-a", 1);
    let sb_b = handle("sb-b", 1);
    for (prefix, sb) in [("a", &sb_a), ("b", &sb_b)] {
        expect_ok(
            one_shot_request(
                &socket,
                &create_request(&format!("{prefix}-create"), sb, &config),
            )
            .unwrap(),
        );
        expect_ok(
            one_shot_request(
                &socket,
                &request(&format!("{prefix}-start"), sb, OperationBody::Start),
            )
            .unwrap(),
        );
    }
    let with_sandboxes = snapshot_process();
    assert_eq!(
        with_sandboxes.threads,
        baseline.threads + 3,
        "2 fixed workers + 1 acceptor thread; no per-sandbox threads"
    );

    let gate = backend.block_next(CallKind::Checkpoint, Some("sb-a"));
    let socket_clone = socket.clone();
    let sb_a_clone = sb_a.clone();
    let blocked = thread::spawn(move || {
        one_shot_request(
            &socket_clone,
            &request("pool-checkpoint-a", &sb_a_clone, OperationBody::Checkpoint),
        )
        .expect("blocked checkpoint response")
    });
    assert!(gate.wait_entered(Duration::from_secs(3)));

    let started = Instant::now();
    let status_b = expect_status(expect_ok(
        one_shot_request(
            &socket,
            &request("pool-status-b", &sb_b, OperationBody::Status),
        )
        .unwrap(),
    ));
    assert_eq!(status_b.state, SandboxState::Running);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "status on another sandbox must not wait on the blocked worker"
    );
    assert_eq!(backend.call_count(CallKind::Status), 1);

    gate.release();
    let checkpoint = expect_checkpoint(expect_ok(blocked.join().unwrap()));
    checkpoint
        .validate(agentvfs::sandbox_runtime::CaptureMode::FsOnly)
        .unwrap();

    flag.signal();
    serve_thread.join().unwrap().expect("serve ok");
    assert_eq!(probe_unix_socket(&socket).unwrap(), SocketProbe::Absent);
    assert!(wait_until(Duration::from_secs(5), || {
        snapshot_process().threads == baseline.threads
    }));
    let after = snapshot_process();
    assert_eq!(
        after.eventfds, baseline.eventfds,
        "eventfd leaked: before {:?} after {:?}",
        baseline.fds, after.fds
    );
    let root = dir.path().display().to_string();
    let leaked_under_root: Vec<&String> = after
        .fds
        .iter()
        .filter(|target| target.contains(&root))
        .collect();
    assert!(
        leaked_under_root.is_empty(),
        "fds leaked under test root: {leaked_under_root:?}"
    );
    assert_eq!(
        after.fds.len(),
        baseline.fds.len(),
        "fd count changed: before {:?} after {:?}",
        baseline.fds,
        after.fds
    );
}

#[test]
fn injected_accept_error_exits_outer_serve_loop_and_cleans_up() {
    let _guard = serial_guard();
    let dir = TestDir::new("err");
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend);
    let socket = dir.join("c.sock");
    let server = RuntimeServer::bind(RuntimeServerConfig::new(&socket, 2), service).expect("bind");
    let injector = server.accept_error_injector();
    let flag = server.shutdown_flag();
    let (tx, rx) = mpsc::channel();
    let serve_thread = thread::spawn(move || {
        let result = server.serve();
        let _ = tx.send(result);
    });
    assert!(wait_until(Duration::from_secs(3), || {
        probe_unix_socket(&socket).unwrap() == SocketProbe::Live
    }));

    injector.trigger();
    let result = rx
        .recv_timeout(Duration::from_secs(3))
        .expect("fatal accept error must break the outer serve loop promptly");
    let error = result.expect_err("serve must return the injected accept error");
    match error {
        ProcessError::SocketIo { path, reason } => {
            assert_eq!(path, socket.display().to_string());
            assert!(reason.contains("accept"), "unexpected reason: {reason}");
        }
        other => panic!("unexpected serve error: {other:?}"),
    }
    serve_thread.join().expect("serve thread joins");
    assert_eq!(probe_unix_socket(&socket).unwrap(), SocketProbe::Absent);
    assert!(!flag.is_signaled());
}

#[test]
fn full_worker_queue_restores_and_completes_requests() {
    let _guard = serial_guard();
    let dir = TestDir::new("queue");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let socket = dir.join("c.sock");
    let server = RuntimeServer::bind(RuntimeServerConfig::new(&socket, 1), service).expect("bind");
    let flag = server.shutdown_flag();
    let serve_thread = thread::spawn(move || server.serve());
    assert!(wait_until(Duration::from_secs(3), || {
        probe_unix_socket(&socket).unwrap() == SocketProbe::Live
    }));

    let sb = handle("sb-q", 1);
    expect_ok(one_shot_request(&socket, &create_request("q-create", &sb, &config)).unwrap());
    expect_ok(one_shot_request(&socket, &request("q-start", &sb, OperationBody::Start)).unwrap());

    let gate = backend.block_next(CallKind::Checkpoint, Some("sb-q"));
    let checkpoint_socket = socket.clone();
    let checkpoint_sb = sb.clone();
    let blocked = thread::spawn(move || {
        one_shot_line(
            &checkpoint_socket,
            &serde_json::to_string(&request(
                "q-checkpoint",
                &checkpoint_sb,
                OperationBody::Checkpoint,
            ))
            .unwrap(),
        )
        .expect("checkpoint response line")
    });
    assert!(gate.wait_entered(Duration::from_secs(3)));

    // One worker is blocked; the bounded queue holds 4 entries, so the 5th
    // connection's line must be restored in the acceptor's pending buffer and
    // retried when a worker frees queue space and pokes the wake eventfd.
    let mut status_threads = Vec::new();
    for index in 0..5 {
        let socket = socket.clone();
        let sb = sb.clone();
        status_threads.push(thread::spawn(move || {
            let line = serde_json::to_string(&request(
                &format!("q-status-{index}"),
                &sb,
                OperationBody::Status,
            ))
            .unwrap();
            one_shot_line(&socket, &line).expect("status response line")
        }));
    }
    std::thread::sleep(Duration::from_millis(150));
    gate.release();
    let checkpoint_line = blocked.join().expect("checkpoint thread joins");
    let checkpoint_value = parse_line_response(&checkpoint_line);
    assert_eq!(checkpoint_value["status"], json!("ok"));
    assert_eq!(checkpoint_value["receipt"]["kind"], json!("checkpoint"));

    for thread in status_threads {
        let line = thread.join().expect("status thread joins");
        let value = parse_line_response(&line);
        assert_eq!(value["status"], json!("ok"), "status response: {value}");
        assert_eq!(value["receipt"]["kind"], json!("status"));
    }
    assert_eq!(backend.call_count(CallKind::Status), 5);
    assert_eq!(backend.call_count(CallKind::Checkpoint), 1);

    flag.signal();
    serve_thread.join().unwrap().expect("serve ok");
}

#[test]
fn malformed_wire_requests_get_structured_errors_and_server_keeps_serving() {
    let _guard = serial_guard();
    let dir = TestDir::new("wire");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let socket = dir.join("c.sock");
    let server = RuntimeServer::bind(RuntimeServerConfig::new(&socket, 1), service).expect("bind");
    let flag = server.shutdown_flag();
    let serve_thread = thread::spawn(move || server.serve());
    assert!(wait_until(Duration::from_secs(3), || {
        probe_unix_socket(&socket).unwrap() == SocketProbe::Live
    }));

    let invalid_utf8 = send_raw(&socket, b"\xff\xfe\n");
    let value = parse_line_response(&invalid_utf8);
    assert_eq!(value["status"], json!("error"));
    assert_eq!(value["error"]["kind"], json!("invalid_request"));
    assert_eq!(value["op_id"], json!("invalid-request"));

    let malformed = send_raw(&socket, b"{\"protocol_version\":1,\"op_id\":\"wire-1\"}\n");
    let value = parse_line_response(&malformed);
    assert_eq!(value["status"], json!("error"));
    assert_eq!(value["error"]["kind"], json!("invalid_request"));
    assert_eq!(value["op_id"], json!("wire-1"));

    let wrong_version = send_raw(
        &socket,
        br#"{"protocol_version":2,"op_id":"wire-2","sandbox":{"sandbox_id":"sb","generation":1},"body":{"kind":"status"}}
"#,
    );
    let value = parse_line_response(&wrong_version);
    assert_eq!(value["status"], json!("error"));
    assert_eq!(value["op_id"], json!("wire-2"));

    let mut oversized = vec![b'a'; MAX_CONTROL_LINE_BYTES + 8];
    oversized.push(b'\n');
    let response = send_raw(&socket, &oversized);
    let value = parse_line_response(&response);
    assert_eq!(value["status"], json!("error"));
    assert_eq!(value["error"]["kind"], json!("invalid_request"));
    assert!(value["error"]["reason"].as_str().unwrap().contains("limit"));

    // The server continues serving valid requests after malformed ones.
    let sb = handle("sb-wire", 1);
    let response = one_shot_request(&socket, &create_request("wire-create", &sb, &config))
        .expect("create after malformed");
    assert_eq!(
        expect_lifecycle(expect_ok(response)).state,
        SandboxState::Preparing
    );
    assert_eq!(backend.call_count(CallKind::Create), 1);

    flag.signal();
    serve_thread.join().unwrap().expect("serve ok");
}
