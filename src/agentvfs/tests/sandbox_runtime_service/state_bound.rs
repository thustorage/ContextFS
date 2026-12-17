use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use agentvfs::sandbox_runtime::sandbox_runtime_service::{RuntimeService, RuntimeServiceConfig};
use agentvfs::sandbox_runtime::{
    CheckpointRef, OperationBody, ResumeMode, RuntimeError, SandboxState,
};
use agentvfs::sandbox_runtime_process::{ProcessStateRecord, ProcessStateStore};
use serde_json::json;

use crate::common::{
    block_state_writes, create_request, dir_non_hidden_bytes, expect_checkpoint, expect_error,
    expect_lifecycle, expect_ok, expect_recovery, expect_status, find_single_process_state_file,
    fs_only_config, handle, mock_checkpoint_commit, ops_files_for_state_file, request,
    restore_state_writes, serial_guard, CallKind, TestBackend, TestDir,
};

fn open_service(dir: &TestDir, backend: Arc<TestBackend>) -> RuntimeService {
    RuntimeService::open(RuntimeServiceConfig {
        state_dir: dir.join("state"),
        backend,
    })
    .expect("open runtime service")
}

struct DirPermGuard {
    path: PathBuf,
    original: u32,
}

impl DirPermGuard {
    fn chmod(path: &Path, mode: u32) -> Self {
        let original = fs::metadata(path).expect("metadata").permissions().mode() & 0o777;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod dir");
        Self {
            path: path.to_path_buf(),
            original,
        }
    }
}

impl Drop for DirPermGuard {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.original));
    }
}

fn operation_file_path(slot_dir: &Path, op_id: &str) -> PathBuf {
    let digest = blake3::hash(op_id.as_bytes()).to_hex();
    slot_dir
        .join("ops")
        .join(format!("op-{}.json", digest.as_str()))
}

const CAP_CROSSING_CHECKPOINTS: u64 = 1350;

fn cross_state_cap(
    service: &RuntimeService,
    sandbox: &agentvfs::sandbox_runtime::SandboxHandle,
    prefix: &str,
) -> (String, String) {
    let mut first_commit = None;
    let mut last_commit = None;
    for index in 1..=CAP_CROSSING_CHECKPOINTS {
        let receipt = expect_checkpoint(expect_ok(service.handle_request(request(
            &format!("{prefix}-ckpt-{index}"),
            sandbox,
            OperationBody::Checkpoint,
        ))));
        let commit = receipt.commit.expect("checkpoint commit").to_string();
        if first_commit.is_none() {
            first_commit = Some(commit.clone());
        }
        last_commit = Some(commit);
    }
    (first_commit.unwrap(), last_commit.unwrap())
}

#[test]
fn state_stays_small_past_former_cap_and_kill_stop_recover_continue() {
    let _guard = serial_guard();
    let dir = TestDir::new("cap");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let state_dir = dir.join("state");

    // Sandbox 1 crosses the former 1 MiB embedded-state cap, then stop/recover.
    let sb_stop = handle("sb-cap-stop", 1);
    expect_ok(service.handle_request(create_request("cap-stop-create", &sb_stop, &config)));
    expect_ok(service.handle_request(request("cap-stop-start", &sb_stop, OperationBody::Start)));
    let (first_commit_hex, last_commit_hex) = cross_state_cap(&service, &sb_stop, "cap-stop");
    let state_files = crate::common::find_process_state_files(&state_dir);
    assert_eq!(state_files.len(), 1);
    let state_file = state_files[0].clone();
    let state_size = std::fs::metadata(&state_file).unwrap().len();
    assert!(
        state_size < 32 * 1024,
        "current state record must stay bounded, got {state_size} bytes"
    );
    let ops_files = ops_files_for_state_file(&state_file);
    assert_eq!(
        ops_files.len() as u64,
        CAP_CROSSING_CHECKPOINTS + 2,
        "create/start plus every checkpoint must have its own operation record"
    );
    let ops_dir = state_file.parent().unwrap().join("ops");
    let ops_bytes = dir_non_hidden_bytes(&ops_dir);
    assert!(
        ops_bytes > 1 << 20,
        "per-operation history should exceed the former 1 MiB cap ({ops_bytes} bytes)"
    );
    let first_op_mode = std::fs::metadata(&ops_files[0])
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(first_op_mode, 0o600);

    // The bounded record still loads through M19's validator.
    let record: ProcessStateRecord = ProcessStateStore::new(state_file.clone())
        .read()
        .expect("state record readable")
        .expect("state record present");
    assert_eq!(record.sandbox_id, "sb-cap-stop");

    // The first checkpoint remains replayable from its per-op file.
    let replayed = expect_checkpoint(expect_ok(service.handle_request(request(
        "cap-stop-ckpt-1",
        &sb_stop,
        OperationBody::Checkpoint,
    ))));
    assert_eq!(replayed.commit.unwrap().to_string(), first_commit_hex);
    assert_eq!(
        backend.call_count(CallKind::Checkpoint),
        CAP_CROSSING_CHECKPOINTS as usize
    );

    let status = expect_status(expect_ok(service.handle_request(request(
        "cap-stop-status",
        &sb_stop,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert_eq!(
        status.last_published.unwrap().commit.to_string(),
        last_commit_hex
    );
    assert!(std::fs::metadata(&state_file).unwrap().len() < 32 * 1024);

    let stopped = expect_lifecycle(expect_ok(service.handle_request(request(
        "cap-stop-stop",
        &sb_stop,
        OperationBody::Stop,
    ))));
    assert_eq!(stopped.state, SandboxState::Stopped);
    let report = expect_recovery(expect_ok(service.handle_request(request(
        "cap-stop-recover",
        &sb_stop,
        OperationBody::Recover,
    ))));
    assert_eq!(report.head.unwrap().to_string(), last_commit_hex);
    assert_eq!(report.checkpoints.len(), CAP_CROSSING_CHECKPOINTS as usize);
    assert_eq!(report.checkpoints[0].commit.to_string(), first_commit_hex);
    assert!(!report.lineage_advanced);
    assert!(!report.fabricated_publication);
    assert!(std::fs::metadata(&state_file).unwrap().len() < 32 * 1024);

    // Sandbox 2 crosses the former cap, then kill/recover.
    let sb_kill = handle("sb-cap-kill", 1);
    expect_ok(service.handle_request(create_request("cap-kill-create", &sb_kill, &config)));
    expect_ok(service.handle_request(request("cap-kill-start", &sb_kill, OperationBody::Start)));
    let (_first_kill_commit, last_kill_commit) = cross_state_cap(&service, &sb_kill, "cap-kill");
    let state_file_kill = crate::common::find_process_state_files(&state_dir)
        .into_iter()
        .find(|path| {
            ProcessStateStore::new(path.clone())
                .read()
                .ok()
                .flatten()
                .map(|record| record.sandbox_id == "sb-cap-kill")
                .unwrap_or(false)
        })
        .expect("kill sandbox state file");
    assert!(std::fs::metadata(&state_file_kill).unwrap().len() < 32 * 1024);

    let killed = expect_lifecycle(expect_ok(service.handle_request(request(
        "cap-kill-kill",
        &sb_kill,
        OperationBody::Kill,
    ))));
    assert_eq!(killed.state, SandboxState::Stopped);
    let report = expect_recovery(expect_ok(service.handle_request(request(
        "cap-kill-recover",
        &sb_kill,
        OperationBody::Recover,
    ))));
    assert_eq!(report.head.unwrap().to_string(), last_kill_commit);
    assert_eq!(report.checkpoints.len(), CAP_CROSSING_CHECKPOINTS as usize);
    let status = expect_status(expect_ok(service.handle_request(request(
        "cap-kill-status",
        &sb_kill,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);
    assert!(std::fs::metadata(&state_file_kill).unwrap().len() < 32 * 1024);
}

#[test]
fn checkpoint_persistence_failure_rolls_back_in_memory_commit() {
    let _guard = serial_guard();
    let dir = TestDir::new("proll");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = Arc::new(open_service(&dir, backend.clone()));
    let sb = handle("sb-persist", 1);
    expect_ok(service.handle_request(create_request("p-create", &sb, &config)));
    expect_ok(service.handle_request(request("p-start", &sb, OperationBody::Start)));
    let first = expect_checkpoint(expect_ok(service.handle_request(request(
        "p-ckpt-1",
        &sb,
        OperationBody::Checkpoint,
    ))));
    let first_commit = first.commit.unwrap();
    let state_dir = dir.join("state");
    let state_file = find_single_process_state_file(&state_dir);
    let ops_before = ops_files_for_state_file(&state_file).len();
    assert_eq!(ops_before, 3, "create/start/checkpoint records");

    let gate = backend.block_next(CallKind::Checkpoint, Some("sb-persist"));
    let worker_service = Arc::clone(&service);
    let worker_sb = sb.clone();
    let worker = thread::spawn(move || {
        worker_service.handle_request(request("p-ckpt-2", &worker_sb, OperationBody::Checkpoint))
    });
    assert!(
        gate.wait_entered(Duration::from_secs(3)),
        "checkpoint did not reach backend"
    );

    // Intermediate Checkpointing state was persisted; now make state writes
    // fail before the backend returns so the final commit fails.
    let backup = block_state_writes(&state_file);
    gate.release();
    let error = expect_error(worker.join().expect("checkpoint thread joins"));
    assert!(
        matches!(error, RuntimeError::InvalidRequest { ref reason } if reason.contains("I/O") || reason.contains("state")),
        "expected diagnostic persistence error, got {error:?}"
    );
    assert_eq!(backend.call_count(CallKind::Checkpoint), 2);
    assert_eq!(
        ops_files_for_state_file(&state_file).len(),
        ops_before,
        "failed commit must remove its per-operation record"
    );
    restore_state_writes(&state_file, &backup);

    // Restoring the persisted file leaves the previous state; status also
    // re-persists the rolled-back in-memory state.
    let status = expect_status(expect_ok(service.handle_request(request(
        "p-status",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert_eq!(status.last_published.unwrap().commit, first_commit);

    // The failed checkpoint's commit is not in the rolled-back committed cache.
    let failed_commit = mock_checkpoint_commit("sb-persist", 1, 2);
    let error = expect_error(service.handle_request(request(
        "p-rollback-failed",
        &sb,
        OperationBody::Rollback {
            target: CheckpointRef {
                commit: failed_commit,
                manifest: None,
                generation: 1,
            },
            mode: ResumeMode::Inplace,
        },
    )));
    assert!(matches!(error, RuntimeError::InvalidState { .. }));

    // A later checkpoint succeeds and is recorded normally.
    let third = expect_checkpoint(expect_ok(service.handle_request(request(
        "p-ckpt-3",
        &sb,
        OperationBody::Checkpoint,
    ))));
    assert_eq!(
        third.commit,
        Some(mock_checkpoint_commit("sb-persist", 1, 3))
    );
    assert_eq!(ops_files_for_state_file(&state_file).len(), ops_before + 1);
}

#[test]
fn stop_cleans_backend_when_state_write_fails() {
    let _guard = serial_guard();
    let dir = TestDir::new("sfail");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let sb = handle("sb-sfail", 1);
    expect_ok(service.handle_request(create_request("s-create", &sb, &config)));
    expect_ok(service.handle_request(request("s-start", &sb, OperationBody::Start)));
    let state_file = find_single_process_state_file(&dir.join("state"));
    let ops_before = ops_files_for_state_file(&state_file).len();
    let backup = block_state_writes(&state_file);

    let error = expect_error(service.handle_request(request("s-stop", &sb, OperationBody::Stop)));
    assert!(
        matches!(error, RuntimeError::InvalidRequest { ref reason } if reason.contains("I/O") || reason.contains("state")),
        "expected diagnostic persistence error, got {error:?}"
    );
    assert_eq!(
        backend.call_count(CallKind::Stop),
        1,
        "backend cleanup must run even when state writes fail"
    );
    assert_eq!(ops_files_for_state_file(&state_file).len(), ops_before);
    restore_state_writes(&state_file, &backup);

    let status = expect_status(expect_ok(service.handle_request(request(
        "s-status",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    let stopped = expect_lifecycle(expect_ok(service.handle_request(request(
        "s-stop-2",
        &sb,
        OperationBody::Stop,
    ))));
    assert_eq!(stopped.state, SandboxState::Stopped);
    assert_eq!(backend.call_count(CallKind::Stop), 2);
}

#[test]
fn post_rename_permission_fault_removes_new_operation_record_and_blocks_replay() {
    let _guard = serial_guard();
    let dir = TestDir::new("permnew");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let sb = handle("sb-perm", 1);
    expect_ok(service.handle_request(create_request("perm-create", &sb, &config)));
    expect_ok(service.handle_request(request("perm-start", &sb, OperationBody::Start)));
    let state_file = find_single_process_state_file(&dir.join("state"));
    let slot_dir = state_file.parent().unwrap().to_path_buf();
    let ops_dir = slot_dir.join("ops");
    assert_eq!(ops_files_for_state_file(&state_file).len(), 2);

    // 0300 permits tmp-file creation and rename but denies opening the
    // directory for the post-rename fsync.
    let guard = DirPermGuard::chmod(&ops_dir, 0o300);
    let error = expect_error(service.handle_request(request(
        "perm-absent",
        &sb,
        OperationBody::Checkpoint,
    )));
    drop(guard);
    assert!(
        matches!(error, RuntimeError::InvalidRequest { ref reason } if reason.contains("Permission denied") || reason.contains("permission") || reason.contains("I/O")),
        "expected diagnostic persistence error, got {error:?}"
    );
    assert_eq!(backend.call_count(CallKind::Checkpoint), 1);
    assert_eq!(
        ops_files_for_state_file(&state_file).len(),
        2,
        "post-rename fault must remove the new operation record"
    );
    assert!(!operation_file_path(&slot_dir, "perm-absent").exists());

    let status = expect_status(expect_ok(service.handle_request(request(
        "perm-status-1",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert!(status.last_published.is_none());

    // The failed op_id must not replay a success after permissions return;
    // retrying executes the real backend operation again.
    let retried = expect_checkpoint(expect_ok(service.handle_request(request(
        "perm-absent",
        &sb,
        OperationBody::Checkpoint,
    ))));
    assert_eq!(
        backend.call_count(CallKind::Checkpoint),
        2,
        "failed op_id must not be replayed as successful"
    );
    assert_eq!(
        retried.commit,
        Some(mock_checkpoint_commit("sb-perm", 1, 2))
    );
    assert_eq!(ops_files_for_state_file(&state_file).len(), 3);
    let status = expect_status(expect_ok(service.handle_request(request(
        "perm-status-2",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(
        status.last_published.unwrap().commit,
        retried.commit.unwrap()
    );
}

#[test]
fn post_rename_permission_fault_restores_previous_operation_record() {
    let _guard = serial_guard();
    let dir = TestDir::new("permold");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let sb = handle("sb-perm-old", 1);
    expect_ok(service.handle_request(create_request("po-create", &sb, &config)));
    expect_ok(service.handle_request(request("po-start", &sb, OperationBody::Start)));
    let state_file = find_single_process_state_file(&dir.join("state"));
    let slot_dir = state_file.parent().unwrap().to_path_buf();
    let ops_dir = slot_dir.join("ops");
    let op_id = "perm-old";
    let op_path = operation_file_path(&slot_dir, op_id);
    let previous_bytes = b"{\"format\":1,\"op_id\":\"perm-old\",\"records\":[]}\n".to_vec();
    fs::write(&op_path, &previous_bytes).expect("seed previous operation record");
    fs::set_permissions(&op_path, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(ops_files_for_state_file(&state_file).len(), 3);

    let guard = DirPermGuard::chmod(&ops_dir, 0o300);
    let error =
        expect_error(service.handle_request(request(op_id, &sb, OperationBody::Checkpoint)));
    drop(guard);
    assert!(matches!(error, RuntimeError::InvalidRequest { .. }));
    assert_eq!(backend.call_count(CallKind::Checkpoint), 1);
    let restored = fs::read(&op_path).expect("previous operation record restored");
    assert_eq!(
        restored, previous_bytes,
        "post-rename fault must restore the prior operation file verbatim"
    );
    assert_eq!(ops_files_for_state_file(&state_file).len(), 3);

    let status = expect_status(expect_ok(service.handle_request(request(
        "po-status",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert!(status.last_published.is_none());

    // Because the restored record is empty, retrying performs the real
    // checkpoint instead of replaying a fabricated success.
    let retried = expect_checkpoint(expect_ok(service.handle_request(request(
        op_id,
        &sb,
        OperationBody::Checkpoint,
    ))));
    assert_eq!(backend.call_count(CallKind::Checkpoint), 2);
    assert_eq!(
        retried.commit,
        Some(mock_checkpoint_commit("sb-perm-old", 1, 2))
    );
    let written: serde_json::Value = serde_json::from_slice(&fs::read(&op_path).unwrap()).unwrap();
    assert_eq!(written["op_id"], json!(op_id));
    assert_eq!(written["records"].as_array().unwrap().len(), 1);
}

#[test]
fn post_rename_state_permission_fault_keeps_state_and_operation_record_consistent() {
    let _guard = serial_guard();
    let dir = TestDir::new("permstate");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let sb = handle("sb-perm-state", 1);
    expect_ok(service.handle_request(create_request("ps-create", &sb, &config)));
    expect_ok(service.handle_request(request("ps-start", &sb, OperationBody::Start)));
    let state_file = find_single_process_state_file(&dir.join("state"));
    let slot_dir = state_file.parent().unwrap().to_path_buf();
    assert_eq!(ops_files_for_state_file(&state_file).len(), 2);

    // 0300 on the slot dir lets the op record and state tmp/rename succeed
    // but denies the state writer's post-rename directory open/fsync.
    let guard = DirPermGuard::chmod(&slot_dir, 0o300);
    let error = expect_error(service.handle_request(request(
        "ps-checkpoint",
        &sb,
        OperationBody::Checkpoint,
    )));
    drop(guard);
    assert!(
        matches!(error, RuntimeError::InvalidRequest { ref reason } if reason.contains("Permission denied") || reason.contains("permission") || reason.contains("I/O")),
        "expected diagnostic persistence error, got {error:?}"
    );
    assert_eq!(backend.call_count(CallKind::Checkpoint), 1);
    assert_eq!(
        ops_files_for_state_file(&state_file).len(),
        2,
        "operation record rolled back when state commit fails"
    );
    let restored: ProcessStateRecord = ProcessStateStore::new(state_file.clone())
        .read()
        .expect("state readable")
        .expect("state present");
    let cache = restored.cache.expect("cache present");
    assert_eq!(cache["state"], json!("running"));
    assert!(cache["last_published"].is_null());

    let status = expect_status(expect_ok(service.handle_request(request(
        "ps-status",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert!(status.last_published.is_none());
    let retried = expect_checkpoint(expect_ok(service.handle_request(request(
        "ps-checkpoint",
        &sb,
        OperationBody::Checkpoint,
    ))));
    assert_eq!(backend.call_count(CallKind::Checkpoint), 2);
    assert_eq!(
        retried.commit,
        Some(mock_checkpoint_commit("sb-perm-state", 1, 2))
    );
    assert_eq!(ops_files_for_state_file(&state_file).len(), 3);
}

#[test]
fn kill_cleans_backend_when_state_write_fails() {
    let _guard = serial_guard();
    let dir = TestDir::new("kfail");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let sb = handle("sb-kfail", 1);
    expect_ok(service.handle_request(create_request("k-create", &sb, &config)));
    expect_ok(service.handle_request(request("k-start", &sb, OperationBody::Start)));
    let state_file = find_single_process_state_file(&dir.join("state"));
    let ops_before = ops_files_for_state_file(&state_file).len();
    let backup = block_state_writes(&state_file);

    let error = expect_error(service.handle_request(request("k-kill", &sb, OperationBody::Kill)));
    assert!(
        matches!(error, RuntimeError::InvalidRequest { ref reason } if reason.contains("I/O") || reason.contains("state")),
        "expected diagnostic persistence error, got {error:?}"
    );
    assert_eq!(
        backend.call_count(CallKind::Kill),
        1,
        "backend cleanup must run even when state writes fail"
    );
    assert_eq!(ops_files_for_state_file(&state_file).len(), ops_before);
    restore_state_writes(&state_file, &backup);

    let status = expect_status(expect_ok(service.handle_request(request(
        "k-status",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    let killed = expect_lifecycle(expect_ok(service.handle_request(request(
        "k-kill-2",
        &sb,
        OperationBody::Kill,
    ))));
    assert_eq!(killed.state, SandboxState::Stopped);
    assert_eq!(backend.call_count(CallKind::Kill), 2);
}
