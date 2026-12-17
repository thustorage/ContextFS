use std::fs;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use agentvfs::sandbox_runtime::sandbox_runtime_service::{RuntimeService, RuntimeServiceConfig};
use agentvfs::sandbox_runtime::{OperationBody, RuntimeError, SandboxState};
use agentvfs::sandbox_runtime_process::{ProcessStateRecord, ProcessStateStore};
use serde_json::json;

use crate::common::{
    block_state_writes, create_request, expect_error, expect_lifecycle, expect_ok, expect_recovery,
    find_single_process_state_file, fs_only_config, handle, ops_files_for_state_file, request,
    restore_state_writes, serial_guard, CallKind, TestBackend, TestDir,
};

fn open_service(dir: &TestDir, backend: Arc<TestBackend>) -> RuntimeService {
    RuntimeService::open(RuntimeServiceConfig {
        state_dir: dir.join("state"),
        backend,
    })
    .expect("open runtime service")
}

fn read_record(state_file: &std::path::Path) -> ProcessStateRecord {
    ProcessStateStore::new(state_file.to_path_buf())
        .read()
        .expect("read state")
        .expect("state present")
}

#[test]
fn create_prepares_transition_before_backend_and_final_commit_failure_is_cleanable() {
    let _guard = serial_guard();
    let dir = TestDir::new("pwcreate");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::with_processes(vec![
        TestBackend::self_process_record("nydusd", "nydusd"),
    ]));
    let service = Arc::new(open_service(&dir, backend.clone()));
    let sb = handle("sb-pw-create", 1);
    let state_dir = dir.join("state");

    let gate = backend.block_next(CallKind::Create, Some("sb-pw-create"));
    let worker_service = Arc::clone(&service);
    let worker_sb = sb.clone();
    let worker_config = config.clone();
    let worker = thread::spawn(move || {
        worker_service.handle_request(create_request("pw-create", &worker_sb, &worker_config))
    });
    assert!(
        gate.wait_entered(Duration::from_secs(3)),
        "create did not reach backend"
    );

    // The service persisted the full transitional Preparing config before
    // entering the backend create call; no operation record exists yet.
    let state_file = find_single_process_state_file(&state_dir);
    let record = read_record(&state_file);
    let cache = record.cache.clone().expect("transition cache present");
    assert_eq!(cache["state"], json!("preparing"));
    assert!(cache["config"].is_object());
    assert!(record.processes.is_empty());
    assert!(ops_files_for_state_file(&state_file).is_empty());

    // Inject final commit operation-record persistence failure.
    let slot_dir = state_file.parent().unwrap().to_path_buf();
    fs::write(slot_dir.join("ops"), b"block-ops").expect("block ops directory");
    gate.release();
    let error = expect_error(worker.join().expect("create worker joins"));
    assert!(matches!(error, RuntimeError::InvalidRequest { .. }));
    assert_eq!(backend.call_count(CallKind::Create), 1);

    // The failed commit did not roll back to Created: Failed keeps config
    // and the backend-returned identities.
    let record = read_record(&state_file);
    let cache = record.cache.clone().expect("failed cache present");
    assert_eq!(cache["state"], json!("failed"));
    assert!(cache["config"].is_object());
    assert_eq!(record.processes.len(), 1);
    assert_eq!(record.processes[0].role, "nydusd");
    assert!(ops_files_for_state_file(&state_file).is_empty());

    // The ops-path fault still fails request loading; the sandbox remains
    // Failed with config and identities rather than becoming unusable.
    let error =
        expect_error(service.handle_request(request("pw-kill-blocked", &sb, OperationBody::Kill)));
    assert!(matches!(error, RuntimeError::InvalidRequest { .. }));
    let record = read_record(&state_file);
    let cache = record.cache.clone().unwrap();
    assert_eq!(cache["state"], json!("failed"));
    assert!(cache["config"].is_object());
    assert_eq!(record.processes.len(), 1);

    // Repair the operation path and retry: Kill completes cleanly.
    fs::remove_file(slot_dir.join("ops")).expect("repair ops path");
    let killed = expect_lifecycle(expect_ok(service.handle_request(request(
        "pw-kill-repaired",
        &sb,
        OperationBody::Kill,
    ))));
    assert_eq!(killed.state, SandboxState::Stopped);
    assert_eq!(backend.call_count(CallKind::Kill), 1);
    let record = read_record(&state_file);
    assert_eq!(record.cache.unwrap()["state"], json!("stopped"));
}

#[test]
fn create_state_file_persist_failure_keeps_failed_config_and_cleanup() {
    let _guard = serial_guard();
    let dir = TestDir::new("pwstate");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::with_processes(vec![
        TestBackend::self_process_record("nydusd", "nydusd"),
    ]));
    let service = Arc::new(open_service(&dir, backend.clone()));
    let sb = handle("sb-pw-state", 1);
    let state_dir = dir.join("state");

    let gate = backend.block_next(CallKind::Create, Some("sb-pw-state"));
    let worker_service = Arc::clone(&service);
    let worker_sb = sb.clone();
    let worker_config = config.clone();
    let worker = thread::spawn(move || {
        worker_service.handle_request(create_request(
            "pw-state-create",
            &worker_sb,
            &worker_config,
        ))
    });
    assert!(gate.wait_entered(Duration::from_secs(3)));
    let state_file = find_single_process_state_file(&state_dir);
    let backup = block_state_writes(&state_file);
    gate.release();
    let error = expect_error(worker.join().expect("create worker joins"));
    assert!(
        matches!(error, RuntimeError::InvalidRequest { ref reason } if reason.contains("state") || reason.contains("directory") || reason.contains("I/O")),
        "expected state persistence error, got {error:?}"
    );
    assert_eq!(backend.call_count(CallKind::Create), 1);
    assert!(
        ops_files_for_state_file(&state_file).is_empty(),
        "failed create must not leave a replayable operation record"
    );

    // Kill still reaches the backend while state writes are blocked.
    let error = expect_error(service.handle_request(request(
        "pw-state-kill-blocked",
        &sb,
        OperationBody::Kill,
    )));
    assert!(matches!(error, RuntimeError::InvalidRequest { .. }));
    assert_eq!(backend.call_count(CallKind::Kill), 1);

    restore_state_writes(&state_file, &backup);
    let killed = expect_lifecycle(expect_ok(service.handle_request(request(
        "pw-state-kill-repaired",
        &sb,
        OperationBody::Kill,
    ))));
    assert_eq!(killed.state, SandboxState::Stopped);
    assert_eq!(backend.call_count(CallKind::Kill), 2);
    let record = read_record(&state_file);
    assert_eq!(record.cache.unwrap()["state"], json!("stopped"));
}

#[test]
fn start_final_commit_failure_keeps_failed_and_recover_executes() {
    let _guard = serial_guard();
    let dir = TestDir::new("pwstart");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::with_processes(vec![
        TestBackend::self_process_record("nydusd", "nydusd"),
        TestBackend::self_process_record("firecracker", "firecracker"),
    ]));
    let service = Arc::new(open_service(&dir, backend.clone()));
    let sb = handle("sb-pw-start", 1);
    let state_dir = dir.join("state");
    expect_ok(service.handle_request(create_request("pw-s-create", &sb, &config)));
    let state_file = find_single_process_state_file(&state_dir);
    let slot_dir = state_file.parent().unwrap().to_path_buf();
    assert_eq!(ops_files_for_state_file(&state_file).len(), 1);

    let gate = backend.block_next(CallKind::Start, Some("sb-pw-start"));
    let worker_service = Arc::clone(&service);
    let worker_sb = sb.clone();
    let worker = thread::spawn(move || {
        worker_service.handle_request(request("pw-s-start", &worker_sb, OperationBody::Start))
    });
    assert!(gate.wait_entered(Duration::from_secs(3)));
    let record = read_record(&state_file);
    let cache = record.cache.clone().unwrap();
    assert_eq!(cache["state"], json!("preparing"));
    assert!(cache["config"].is_object());
    // Replace the ops directory with a regular file so the start commit's
    // operation-record write fails after the backend has started.
    let ops_backup = slot_dir.join("ops.bak");
    fs::rename(slot_dir.join("ops"), &ops_backup).expect("backup ops dir");
    fs::write(slot_dir.join("ops"), b"block-ops").expect("block ops path");
    gate.release();
    let error = expect_error(worker.join().expect("start worker joins"));
    assert!(matches!(error, RuntimeError::InvalidRequest { .. }));
    assert_eq!(backend.call_count(CallKind::Start), 1);

    let record = read_record(&state_file);
    let cache = record.cache.clone().unwrap();
    assert_eq!(cache["state"], json!("failed"));
    assert!(cache["config"].is_object());
    assert_eq!(record.processes.len(), 2);
    assert!(record.process("nydusd").is_some());
    assert!(record.process("firecracker").is_some());

    // Request loading still fails while the ops path is corrupt; the
    // persisted Failed state retains both identities.
    let error = expect_error(service.handle_request(request(
        "pw-s-recover-blocked",
        &sb,
        OperationBody::Recover,
    )));
    assert!(matches!(error, RuntimeError::InvalidRequest { .. }));
    let record = read_record(&state_file);
    assert_eq!(record.cache.clone().unwrap()["state"], json!("failed"));
    assert_eq!(record.processes.len(), 2);

    fs::remove_file(slot_dir.join("ops")).expect("repair ops path");
    fs::rename(&ops_backup, slot_dir.join("ops")).expect("restore ops dir");
    let report = expect_recovery(expect_ok(service.handle_request(request(
        "pw-s-recover-repaired",
        &sb,
        OperationBody::Recover,
    ))));
    assert!(!report.fabricated_publication);
    assert_eq!(backend.call_count(CallKind::Recover), 1);
    let record = read_record(&state_file);
    assert_eq!(record.cache.unwrap()["state"], json!("stopped"));
}

#[test]
fn start_state_file_persist_failure_keeps_failed_and_recover_cleans() {
    let _guard = serial_guard();
    let dir = TestDir::new("pwstartstate");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::with_processes(vec![
        TestBackend::self_process_record("nydusd", "nydusd"),
        TestBackend::self_process_record("firecracker", "firecracker"),
    ]));
    let service = Arc::new(open_service(&dir, backend.clone()));
    let sb = handle("sb-pw-start-state", 1);
    let state_dir = dir.join("state");
    expect_ok(service.handle_request(create_request("pw-ss-create", &sb, &config)));
    let state_file = find_single_process_state_file(&state_dir);
    let ops_before = ops_files_for_state_file(&state_file).len();
    let gate = backend.block_next(CallKind::Start, Some("sb-pw-start-state"));
    let worker_service = Arc::clone(&service);
    let worker_sb = sb.clone();
    let worker = thread::spawn(move || {
        worker_service.handle_request(request("pw-ss-start", &worker_sb, OperationBody::Start))
    });
    assert!(gate.wait_entered(Duration::from_secs(3)));
    let backup = block_state_writes(&state_file);
    gate.release();
    let error = expect_error(worker.join().expect("start worker joins"));
    assert!(
        matches!(error, RuntimeError::InvalidRequest { ref reason } if reason.contains("state") || reason.contains("directory") || reason.contains("I/O")),
        "expected state persistence error, got {error:?}"
    );
    assert_eq!(backend.call_count(CallKind::Start), 1);
    assert_eq!(
        ops_files_for_state_file(&state_file).len(),
        ops_before,
        "failed start commit must roll back its operation record"
    );
    let error = expect_error(service.handle_request(request(
        "pw-ss-recover-blocked",
        &sb,
        OperationBody::Recover,
    )));
    assert!(matches!(error, RuntimeError::InvalidRequest { .. }));
    assert_eq!(
        backend.call_count(CallKind::Recover),
        1,
        "recover must reach backend cleanup while state writes are blocked"
    );
    restore_state_writes(&state_file, &backup);
    let report = expect_recovery(expect_ok(service.handle_request(request(
        "pw-ss-recover-repaired",
        &sb,
        OperationBody::Recover,
    ))));
    assert!(!report.fabricated_publication);
    assert_eq!(backend.call_count(CallKind::Recover), 2);
    let record = read_record(&state_file);
    let cache = record.cache.clone().unwrap();
    assert_eq!(cache["state"], json!("stopped"));
    assert!(cache["config"].is_object());
    assert_eq!(record.processes.len(), 2);
}
