use std::sync::Arc;

use agentvfs::sandbox_runtime::sandbox_runtime_service::{RuntimeService, RuntimeServiceConfig};
use agentvfs::sandbox_runtime::{OperationBody, RuntimeError, SandboxState};
use agentvfs::sandbox_runtime_process::ProcessStateStore;
use serde_json::json;

use crate::common::{
    block_state_writes, create_request, expect_error, expect_ok, expect_recovery, expect_status,
    find_single_process_state_file, fs_only_config, handle, request, restore_state_writes,
    serial_guard, CallKind, TestBackend, TestDir,
};

fn open_service(dir: &TestDir, backend: Arc<TestBackend>) -> RuntimeService {
    RuntimeService::open(RuntimeServiceConfig {
        state_dir: dir.join("state"),
        backend,
    })
    .expect("open runtime service")
}

#[test]
fn status_refreshes_processes_and_fails_unhealthy_active_sandbox() {
    let _guard = serial_guard();
    let dir = TestDir::new("health");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let sb = handle("sb-health", 1);
    expect_ok(service.handle_request(create_request("h-create", &sb, &config)));
    expect_ok(service.handle_request(request("h-start", &sb, OperationBody::Start)));
    let state_file = find_single_process_state_file(&dir.join("state"));

    let process = TestBackend::self_process_record("firecracker", "firecracker");
    backend.set_status_outcome(true, vec![process]);
    let status = expect_status(expect_ok(service.handle_request(request(
        "h-status-1",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    let record = ProcessStateStore::new(state_file.clone())
        .read()
        .expect("read state")
        .expect("state present");
    assert_eq!(record.processes.len(), 1);
    assert_eq!(record.process("firecracker").unwrap().role, "firecracker");

    backend.set_status_outcome(false, Vec::new());
    let status = expect_status(expect_ok(service.handle_request(request(
        "h-status-2",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(
        status.state,
        SandboxState::Failed,
        "unhealthy active sandbox must transition to Failed"
    );
    let record = ProcessStateStore::new(state_file.clone())
        .read()
        .expect("read state")
        .expect("state present");
    assert!(record.processes.is_empty(), "process records refreshed");
    assert_eq!(record.cache.unwrap()["state"], json!("failed"));

    // Failed is a non-active state: further unhealthy status reports stay Failed.
    let status = expect_status(expect_ok(service.handle_request(request(
        "h-status-3",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Failed);

    let report = expect_recovery(expect_ok(service.handle_request(request(
        "h-recover",
        &sb,
        OperationBody::Recover,
    ))));
    assert!(report.head.is_none());
    let status = expect_status(expect_ok(service.handle_request(request(
        "h-status-4",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);
    assert_eq!(backend.call_count(CallKind::Status), 4);
}

#[test]
fn status_allows_expected_non_running_states_and_marks_preparing_unhealthy() {
    let _guard = serial_guard();
    let dir = TestDir::new("health2");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());

    // A Stopped sandbox with no processes is expected, not a new failure.
    let sb = handle("sb-stopped", 1);
    expect_ok(service.handle_request(create_request("hs-create", &sb, &config)));
    expect_ok(service.handle_request(request("hs-start", &sb, OperationBody::Start)));
    expect_ok(service.handle_request(request("hs-stop", &sb, OperationBody::Stop)));
    backend.set_status_outcome(false, Vec::new());
    let status = expect_status(expect_ok(service.handle_request(request(
        "hs-status",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);

    // Preparing is an active state: missing processes transition to Failed.
    let preparing = handle("sb-preparing", 1);
    expect_ok(service.handle_request(create_request("hp-create", &preparing, &config)));
    let status = expect_status(expect_ok(service.handle_request(request(
        "hp-status",
        &preparing,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Failed);
}

#[test]
fn status_health_transition_persistence_failure_rolls_back_in_memory() {
    let _guard = serial_guard();
    let dir = TestDir::new("health3");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = Arc::new(open_service(&dir, backend.clone()));
    let sb = handle("sb-hw", 1);
    expect_ok(service.handle_request(create_request("hw-create", &sb, &config)));
    expect_ok(service.handle_request(request("hw-start", &sb, OperationBody::Start)));
    let state_file = find_single_process_state_file(&dir.join("state"));

    backend.set_status_outcome(false, Vec::new());
    let backup = block_state_writes(&state_file);
    let error =
        expect_error(service.handle_request(request("hw-status-fail", &sb, OperationBody::Status)));
    assert!(matches!(error, RuntimeError::InvalidRequest { .. }));
    restore_state_writes(&state_file, &backup);

    // In-memory state was not mutated by the failed health commit.
    backend.set_status_outcome(true, Vec::new());
    let status = expect_status(expect_ok(service.handle_request(request(
        "hw-status-ok",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
}
