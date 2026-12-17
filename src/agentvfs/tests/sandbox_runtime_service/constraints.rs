use std::sync::Arc;
use std::thread;
use std::time::Duration;

use agentvfs::sandbox_runtime::sandbox_runtime_service::{
    RuntimeService, RuntimeServiceConfig, MAX_CONTROL_LINE_BYTES,
};
use agentvfs::sandbox_runtime::{
    OperationBody, RuntimeError, SandboxState, RUNTIME_PROTOCOL_VERSION,
};
use serde_json::{json, Value};

use crate::common::{
    create_request, expect_checkpoint, expect_error, expect_lifecycle, expect_ok, expect_status,
    fs_only_config, handle, request, serial_guard, CallKind, TestBackend, TestDir,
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

fn assert_invalid_request_line(text: &str) -> Value {
    let value: Value = serde_json::from_str(text).expect("response is valid JSON");
    assert_eq!(value["status"], json!("error"), "response: {value}");
    assert_eq!(
        value["error"]["kind"],
        json!("invalid_request"),
        "response: {value}"
    );
    value
}

#[test]
fn per_sandbox_operation_lock_returns_busy_and_serializes() {
    let _guard = serial_guard();
    let dir = TestDir::new("busy");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let sb = handle("sb-busy", 1);
    expect_ok(service.handle_request(create_request("busy-create", &sb, &config)));
    expect_ok(service.handle_request(request("busy-start", &sb, OperationBody::Start)));

    let gate = backend.block_next(CallKind::Checkpoint, Some("sb-busy"));
    let worker_service = Arc::clone(&service);
    let worker_sb = sb.clone();
    let worker = thread::spawn(move || {
        worker_service.handle_request(request(
            "busy-checkpoint",
            &worker_sb,
            OperationBody::Checkpoint,
        ))
    });
    assert!(
        gate.wait_entered(Duration::from_secs(3)),
        "checkpoint did not reach backend"
    );

    let busy_status =
        expect_error(service.handle_request(request("busy-status", &sb, OperationBody::Status)));
    assert_eq!(
        busy_status,
        RuntimeError::Busy {
            state: SandboxState::Checkpointing
        }
    );

    let busy = expect_error(service.handle_request(request("busy-stop", &sb, OperationBody::Stop)));
    assert_eq!(
        busy,
        RuntimeError::Busy {
            state: SandboxState::Checkpointing
        }
    );
    let busy_start =
        expect_error(service.handle_request(request("busy-start-2", &sb, OperationBody::Start)));
    assert_eq!(
        busy_start,
        RuntimeError::Busy {
            state: SandboxState::Checkpointing
        }
    );
    assert_eq!(backend.call_count(CallKind::Stop), 0);

    gate.release();
    let response = worker.join().expect("checkpoint thread joins");
    let checkpoint = expect_checkpoint(expect_ok(response));
    checkpoint
        .validate(agentvfs::sandbox_runtime::CaptureMode::FsOnly)
        .unwrap();
    let stopped = expect_lifecycle(expect_ok(service.handle_request(request(
        "busy-stop-2",
        &sb,
        OperationBody::Stop,
    ))));
    assert_eq!(stopped.state, SandboxState::Stopped);
    assert_eq!(backend.call_count(CallKind::Checkpoint), 1);
    assert_eq!(backend.call_count(CallKind::Stop), 1);
}

#[test]
fn different_sandboxes_run_concurrently_without_a_global_lock() {
    let _guard = serial_guard();
    let dir = TestDir::new("par");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let sb_a = handle("sb-a", 1);
    let sb_b = handle("sb-b", 1);
    for (prefix, sb) in [("a", &sb_a), ("b", &sb_b)] {
        expect_ok(service.handle_request(create_request(&format!("{prefix}-create"), sb, &config)));
        expect_ok(service.handle_request(request(
            &format!("{prefix}-start"),
            sb,
            OperationBody::Start,
        )));
    }
    let _rendezvous = backend.set_rendezvous(CallKind::Checkpoint, 2);
    let service_a = Arc::clone(&service);
    let sb_a_clone = sb_a.clone();
    let service_b = Arc::clone(&service);
    let sb_b_clone = sb_b.clone();
    let thread_a = thread::spawn(move || {
        service_a.handle_request(request(
            "par-checkpoint-a",
            &sb_a_clone,
            OperationBody::Checkpoint,
        ))
    });
    let thread_b = thread::spawn(move || {
        service_b.handle_request(request(
            "par-checkpoint-b",
            &sb_b_clone,
            OperationBody::Checkpoint,
        ))
    });
    let response_a = thread_a.join().expect("thread a joins");
    let response_b = thread_b.join().expect("thread b joins");
    let checkpoint_a = expect_checkpoint(expect_ok(response_a));
    let checkpoint_b = expect_checkpoint(expect_ok(response_b));
    checkpoint_a
        .validate(agentvfs::sandbox_runtime::CaptureMode::FsOnly)
        .unwrap();
    checkpoint_b
        .validate(agentvfs::sandbox_runtime::CaptureMode::FsOnly)
        .unwrap();
    assert_ne!(checkpoint_a.commit, checkpoint_b.commit);
    assert_eq!(backend.call_count(CallKind::Checkpoint), 2);
}

#[test]
fn malformed_control_lines_map_to_structured_invalid_request() {
    let _guard = serial_guard();
    let dir = TestDir::new("mal");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());

    let value = assert_invalid_request_line(&service.handle_line_bytes(b"{"));
    assert_eq!(value["op_id"], json!("invalid-request"));

    let value = assert_invalid_request_line(
        &service.handle_line_bytes(br#"{"protocol_version":1,"op_id":"mal-1"}"#),
    );
    assert_eq!(value["op_id"], json!("mal-1"));

    let value = assert_invalid_request_line(&service.handle_line_bytes(
        br#"{"protocol_version":1,"op_id":"mal-2","sandbox":{"sandbox_id":"sb","generation":1},"body":{"kind":"start"},"extra":true}"#,
    ));
    assert_eq!(value["op_id"], json!("mal-2"));

    let value = assert_invalid_request_line(&service.handle_line_bytes(
        br#"{"protocol_version":999,"op_id":"mal-3","sandbox":{"sandbox_id":"sb","generation":1},"body":{"kind":"start"}}"#,
    ));
    assert_eq!(value["op_id"], json!("mal-3"));
    assert!(value["error"]["reason"]
        .as_str()
        .unwrap()
        .contains("protocol_version"));

    let value = assert_invalid_request_line(&service.handle_line_bytes(b"\xff\xfe\xfd"));
    assert_eq!(value["op_id"], json!("invalid-request"));

    let oversized = vec![b'a'; MAX_CONTROL_LINE_BYTES + 1];
    let value = assert_invalid_request_line(&service.handle_line_bytes(&oversized));
    assert_eq!(value["op_id"], json!("invalid-request"));
    assert!(value["error"]["reason"].as_str().unwrap().contains("limit"));

    // Malformed requests never reach the backend or create sandbox state.
    assert!(backend.calls().is_empty());

    let sb = handle("sb-mal", 1);
    expect_ok(service.handle_request(create_request("mal-create", &sb, &config)));
    let mut bad_version = request("mal-version", &sb, OperationBody::Start);
    bad_version.protocol_version = RUNTIME_PROTOCOL_VERSION + 1;
    let error = expect_error(service.handle_request(bad_version));
    assert!(matches!(error, RuntimeError::InvalidRequest { .. }));
    let status = expect_status(expect_ok(service.handle_request(request(
        "mal-status",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Preparing);
    assert_eq!(backend.call_count(CallKind::Start), 0);
}

#[test]
fn invalid_state_transitions_leave_state_and_backend_unchanged() {
    let _guard = serial_guard();
    let dir = TestDir::new("inv");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let sb = handle("sb-inv", 1);

    let error = expect_error(service.handle_request(request(
        "inv-start-unknown",
        &sb,
        OperationBody::Start,
    )));
    assert!(matches!(
        error,
        RuntimeError::InvalidState {
            state: SandboxState::Created,
            operation: agentvfs::sandbox_runtime::OperationKind::Start,
            ..
        }
    ));
    assert!(backend.calls().is_empty());

    expect_ok(service.handle_request(create_request("inv-create", &sb, &config)));
    let error = expect_error(service.handle_request(request(
        "inv-checkpoint-preparing",
        &sb,
        OperationBody::Checkpoint,
    )));
    assert!(matches!(error, RuntimeError::InvalidState { .. }));

    expect_ok(service.handle_request(request("inv-start", &sb, OperationBody::Start)));
    let error =
        expect_error(service.handle_request(request("inv-start-again", &sb, OperationBody::Start)));
    assert!(matches!(error, RuntimeError::InvalidState { .. }));
    assert_eq!(backend.call_count(CallKind::Start), 1);
    assert_eq!(backend.call_count(CallKind::Checkpoint), 0);

    expect_ok(service.handle_request(request("inv-stop", &sb, OperationBody::Stop)));
    let error =
        expect_error(service.handle_request(request("inv-stop-again", &sb, OperationBody::Stop)));
    assert!(matches!(error, RuntimeError::InvalidState { .. }));
    let error = expect_error(service.handle_request(request(
        "inv-start-stopped",
        &sb,
        OperationBody::Start,
    )));
    assert!(matches!(error, RuntimeError::InvalidState { .. }));
    let status = expect_status(expect_ok(service.handle_request(request(
        "inv-status",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);
    assert_eq!(backend.call_count(CallKind::Stop), 1);
    assert_eq!(backend.call_count(CallKind::Start), 1);

    let unknown = handle("sb-inv", 2);
    let error = expect_error(service.handle_request(request(
        "inv-status-gen2",
        &unknown,
        OperationBody::Status,
    )));
    assert!(matches!(error, RuntimeError::InvalidState { .. }));
}
