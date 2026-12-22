use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use agentvfs::hash::Hash;
use agentvfs::sandbox_runtime::sandbox_runtime_service::{RuntimeService, RuntimeServiceConfig};
use agentvfs::sandbox_runtime::{
    CapturedArtifactRef, CheckpointRef, OperationBody, Receipt, ResumeMode, RuntimeError,
    SandboxState,
};

use crate::common::{
    create_request, expect_checkpoint, expect_error, expect_lifecycle, expect_ok, expect_recovery,
    expect_rollback, expect_status, fs_only_config, handle, live_deferred_config, request,
    serial_guard, CallKind, TestBackend, TestDir,
};

fn open_service(dir: &TestDir, backend: Arc<TestBackend>) -> RuntimeService {
    RuntimeService::open(RuntimeServiceConfig {
        state_dir: dir.join("state"),
        backend,
    })
    .expect("open runtime service")
}

fn find_state_file(state_dir: &std::path::Path) -> std::path::PathBuf {
    for entry in std::fs::read_dir(state_dir).expect("read state dir") {
        let entry = entry.expect("entry");
        if entry.file_type().unwrap().is_dir() {
            let candidate = entry.path().join("process-state.json");
            if candidate.exists() {
                return candidate;
            }
        }
    }
    panic!("no process-state.json under {}", state_dir.display());
}

#[test]
fn full_fs_only_lifecycle_and_receipts() {
    let _guard = serial_guard();
    let dir = TestDir::new("life");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let sb = handle("sb-1", 1);

    let unknown = service.handle_request(request("st-0", &sb, OperationBody::Status));
    assert!(matches!(
        expect_error(unknown),
        RuntimeError::InvalidState {
            operation: agentvfs::sandbox_runtime::OperationKind::Status,
            ..
        }
    ));

    let created = expect_lifecycle(expect_ok(service.handle_request(create_request(
        "op-create",
        &sb,
        &config,
    ))));
    assert_eq!(
        created.operation,
        agentvfs::sandbox_runtime::OperationKind::Create
    );
    assert_eq!(created.state, SandboxState::Preparing);
    assert_eq!(created.sandbox, sb);
    assert_eq!(created.timings.setup_us, 1);
    assert_eq!(created.timings.nydusd_spawn_us, 2);
    assert_eq!(created.timings.nydusd_ready_us, 3);
    assert_eq!(created.timings.total_us, 6);

    let preparing = expect_status(expect_ok(service.handle_request(request(
        "st-1",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(preparing.state, SandboxState::Preparing);
    assert_eq!(
        preparing.capture_mode,
        agentvfs::sandbox_runtime::CaptureMode::FsOnly
    );
    assert!(preparing.last_published.is_none());
    assert!(preparing.pending.is_none());

    let started = expect_lifecycle(expect_ok(service.handle_request(request(
        "op-start",
        &sb,
        OperationBody::Start,
    ))));
    assert_eq!(
        started.operation,
        agentvfs::sandbox_runtime::OperationKind::Start
    );
    assert_eq!(started.state, SandboxState::Running);
    assert_eq!(started.timings.fc_spawn_us, 7);
    assert_eq!(started.timings.fc_api_ready_us, 8);
    assert_eq!(started.timings.machine_config_us, 9);
    assert_eq!(started.timings.boot_source_us, 10);
    assert_eq!(started.timings.fs_attach_us, 11);
    assert_eq!(started.timings.instance_start_us, 12);
    assert_eq!(started.timings.guest_ready_us, 13);
    assert_eq!(started.timings.total_us, 70);

    let running = expect_status(expect_ok(service.handle_request(request(
        "st-2",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(running.state, SandboxState::Running);
    assert!(running.last_published.is_none());

    let checkpoint = expect_checkpoint(expect_ok(service.handle_request(request(
        "op-checkpoint-1",
        &sb,
        OperationBody::Checkpoint,
    ))));
    checkpoint
        .validate(agentvfs::sandbox_runtime::CaptureMode::FsOnly)
        .expect("fs_only checkpoint receipt validates");
    assert_eq!(checkpoint.state, SandboxState::Running);
    assert!(checkpoint.commit.unwrap() != Hash([0; 32]));
    assert!(checkpoint.tree_root != Hash([0; 32]));
    assert!(checkpoint.manifest.is_none());
    assert!(checkpoint.manifest_depth.is_none());
    assert!(checkpoint.runtime_snapshot_ref.is_none());
    assert!(checkpoint.runtime_compat.is_none());
    assert_eq!(
        checkpoint.watermark,
        agentvfs::sandbox_runtime::CheckpointWatermark::Published
    );
    assert!(checkpoint.lineage_advanced);
    let commit1 = checkpoint.commit.unwrap();

    let after_checkpoint = expect_status(expect_ok(service.handle_request(request(
        "st-3",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(after_checkpoint.state, SandboxState::Running);
    let last_published = after_checkpoint
        .last_published
        .clone()
        .expect("last published");
    assert_eq!(last_published.commit, commit1);
    assert!(last_published.manifest.is_none());
    assert_eq!(last_published.generation, 1);
    assert!(after_checkpoint.pending.is_none());

    let rollback = expect_rollback(expect_ok(service.handle_request(request(
        "op-rollback-1",
        &sb,
        OperationBody::Rollback {
            target: last_published.clone(),
            mode: ResumeMode::Inplace,
        },
    ))));
    rollback.validate().expect("rollback receipt validates");
    assert_eq!(rollback.state, SandboxState::Running);
    assert_eq!(rollback.target_commit, commit1);
    assert!(rollback.target_manifest.is_none());
    assert_eq!(rollback.mode, ResumeMode::Inplace);
    assert_eq!(rollback.generation, 1);
    assert!(!rollback.resume_token.as_str().is_empty());
    let rollback_calls = backend.calls();
    let rollback_call = rollback_calls
        .iter()
        .find(|call| call.kind == CallKind::Rollback)
        .expect("rollback backend call recorded");
    assert_eq!(rollback_call.op_id, "op-rollback-1");
    assert_eq!(rollback_call.sandbox_id, "sb-1");
    assert_eq!(rollback_call.generation, 1);
    assert_eq!(rollback_call.target_commit, Some(commit1));

    let after_rollback = expect_status(expect_ok(service.handle_request(request(
        "st-4",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(after_rollback.state, SandboxState::Running);
    assert_eq!(after_rollback.last_published.unwrap().commit, commit1);

    let stopped = expect_lifecycle(expect_ok(service.handle_request(request(
        "op-stop",
        &sb,
        OperationBody::Stop,
    ))));
    assert_eq!(
        stopped.operation,
        agentvfs::sandbox_runtime::OperationKind::Stop
    );
    assert_eq!(stopped.state, SandboxState::Stopped);
    let after_stop = expect_status(expect_ok(service.handle_request(request(
        "st-5",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(after_stop.state, SandboxState::Stopped);
    assert_eq!(after_stop.last_published.unwrap().commit, commit1);

    let state_file = find_state_file(&dir.join("state"));
    let mode = std::fs::metadata(&state_file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "process state file must be 0600");

    assert_eq!(backend.call_count(CallKind::Create), 1);
    assert_eq!(backend.call_count(CallKind::Start), 1);
    assert_eq!(backend.call_count(CallKind::Checkpoint), 1);
    assert_eq!(backend.call_count(CallKind::Rollback), 1);
    assert_eq!(backend.call_count(CallKind::Stop), 1);
    assert_eq!(backend.call_count(CallKind::Kill), 0);
    assert_eq!(backend.call_count(CallKind::Status), 5);
}

#[test]
fn kill_and_recover_flow() {
    let _guard = serial_guard();
    let dir = TestDir::new("kill");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let sb = handle("sb-kill", 1);
    expect_ok(service.handle_request(create_request("k-create", &sb, &config)));
    expect_ok(service.handle_request(request("k-start", &sb, OperationBody::Start)));
    let commit = expect_checkpoint(expect_ok(service.handle_request(request(
        "k-checkpoint",
        &sb,
        OperationBody::Checkpoint,
    ))))
    .commit
    .unwrap();

    let kill = expect_lifecycle(expect_ok(service.handle_request(request(
        "k-kill",
        &sb,
        OperationBody::Kill,
    ))));
    assert_eq!(
        kill.operation,
        agentvfs::sandbox_runtime::OperationKind::Kill
    );
    assert_eq!(kill.state, SandboxState::Stopped);
    assert_eq!(backend.call_count(CallKind::Kill), 1);

    let report = expect_recovery(expect_ok(service.handle_request(request(
        "k-recover",
        &sb,
        OperationBody::Recover,
    ))));
    assert_eq!(report.sandbox, sb);
    assert_eq!(report.branch, "main");
    assert_eq!(report.head, Some(commit));
    assert_eq!(report.checkpoints.len(), 1);
    assert_eq!(report.checkpoints[0].commit, commit);
    assert!(!report.cache_rebuilt);
    assert!(report.orphaned_commits.is_empty());
    assert!(matches!(
        report.pending,
        agentvfs::sandbox_runtime::PendingRecoveryOutcome::None
    ));
    assert_eq!(
        report.committed_truth,
        agentvfs::sandbox_runtime::TruthAuthority::Cas
    );
    assert!(!report.lineage_advanced);
    assert!(!report.fabricated_publication);

    let after_recover = expect_status(expect_ok(service.handle_request(request(
        "k-status",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(after_recover.state, SandboxState::Stopped);
    assert_eq!(after_recover.last_published.unwrap().commit, commit);

    // Recover is only valid from Failed or Stopped.
    let sb2 = handle("sb-running", 1);
    expect_ok(service.handle_request(create_request("r-create", &sb2, &config)));
    expect_ok(service.handle_request(request("r-start", &sb2, OperationBody::Start)));
    let error =
        expect_error(service.handle_request(request("r-recover", &sb2, OperationBody::Recover)));
    assert!(matches!(
        error,
        RuntimeError::InvalidState {
            state: SandboxState::Running,
            operation: agentvfs::sandbox_runtime::OperationKind::Recover,
            ..
        }
    ));

    // A failed start enters Failed and can be recovered to Stopped.
    let sb3 = handle("sb-failed", 1);
    expect_ok(service.handle_request(create_request("f-create", &sb3, &config)));
    backend.fail_next(
        CallKind::Start,
        RuntimeError::Timeout {
            phase: "boot".into(),
            timeout_ms: 10,
        },
    );
    assert!(matches!(
        expect_error(service.handle_request(request("f-start", &sb3, OperationBody::Start))),
        RuntimeError::Timeout { .. }
    ));
    let failed = expect_status(expect_ok(service.handle_request(request(
        "f-status",
        &sb3,
        OperationBody::Status,
    ))));
    assert_eq!(failed.state, SandboxState::Failed);
    assert!(failed.last_published.is_none());
    let report = expect_recovery(expect_ok(service.handle_request(request(
        "f-recover",
        &sb3,
        OperationBody::Recover,
    ))));
    assert!(report.head.is_none());
    assert!(report.checkpoints.is_empty());
    let recovered = expect_status(expect_ok(service.handle_request(request(
        "f-status-2",
        &sb3,
        OperationBody::Status,
    ))));
    assert_eq!(recovered.state, SandboxState::Stopped);
}

#[test]
fn phase2_boundaries_and_warm_pool_not_implemented() {
    let _guard = serial_guard();
    let dir = TestDir::new("p2");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let sb = handle("sb-p2", 1);
    expect_ok(service.handle_request(create_request("p2-create", &sb, &config)));
    expect_ok(service.handle_request(request("p2-start", &sb, OperationBody::Start)));
    let commit = expect_checkpoint(expect_ok(service.handle_request(request(
        "p2-checkpoint",
        &sb,
        OperationBody::Checkpoint,
    ))))
    .commit
    .unwrap();
    let target = CheckpointRef {
        commit,
        manifest: None,
        generation: 1,
    };
    let artifact = CapturedArtifactRef {
        operation_id: agentvfs::sandbox_runtime::OperationId::new("p2-land").unwrap(),
        manifest: Hash([7; 32]),
        manifest_depth: 0,
    };

    let cases = [
        (
            "p2-land",
            OperationBody::Land { artifact },
            "memory land in fs_only",
        ),
        (
            "p2-restore",
            OperationBody::Restore {
                target: target.clone(),
            },
            "restore in fs_only",
        ),
        (
            "p2-fork",
            OperationBody::Fork {
                parent: target.clone(),
                children: vec![handle("child", 1)],
            },
            "fork in fs_only",
        ),
        (
            "p2-rollback-restore",
            OperationBody::Rollback {
                target: target.clone(),
                mode: ResumeMode::Restore,
            },
            "rollback mode=restore in fs_only",
        ),
    ];
    for (op_id, body, expected_feature) in cases {
        let error = expect_error(service.handle_request(request(op_id, &sb, body)));
        assert!(
            matches!(error, RuntimeError::NotImplemented { ref feature } if feature.contains(expected_feature)),
            "op {op_id} returned {error:?}"
        );
    }
    assert_eq!(backend.call_count(CallKind::Rollback), 0);
    let still_running = expect_status(expect_ok(service.handle_request(request(
        "p2-status",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(still_running.state, SandboxState::Running);

    // Phase 2 service accepts live_deferred creation (the backend owns the
    // live capture/restore boundary); warm pool stays Phase 3.
    let live = live_deferred_config(&dir);
    let created = expect_lifecycle(expect_ok(service.handle_request(create_request(
        "p2-live",
        &handle("sb-live", 1),
        &live,
    ))));
    assert_eq!(created.state, SandboxState::Preparing);
    assert_eq!(backend.call_count(CallKind::Create), 2);
    let live_status = expect_status(expect_ok(service.handle_request(request(
        "p2-live-status",
        &handle("sb-live", 1),
        OperationBody::Status,
    ))));
    assert_eq!(
        live_status.capture_mode,
        agentvfs::sandbox_runtime::CaptureMode::LiveDeferred
    );

    let mut warm = fs_only_config(&dir);
    warm.pool.fc_warm = 2;
    let error = expect_error(service.handle_request(create_request(
        "p2-warm",
        &handle("sb-warm", 1),
        &warm,
    )));
    assert!(
        matches!(error, RuntimeError::NotImplemented { ref feature } if feature.contains("warm pool"))
    );
    assert_eq!(backend.call_count(CallKind::Create), 2);
}

#[test]
fn idempotent_replay_and_operation_id_conflicts() {
    let _guard = serial_guard();
    let dir = TestDir::new("idem");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let sb = handle("sb-idem", 1);
    expect_ok(service.handle_request(create_request("i-create", &sb, &config)));
    let start_request = request("i-start", &sb, OperationBody::Start);
    let start_receipt = expect_ok(service.handle_request(start_request.clone()));
    let replayed = expect_ok(service.handle_request(start_request));
    assert_eq!(replayed, start_receipt);
    assert_eq!(backend.call_count(CallKind::Start), 1);

    let checkpoint_request = request("i-checkpoint", &sb, OperationBody::Checkpoint);
    let checkpoint_receipt = expect_ok(service.handle_request(checkpoint_request.clone()));
    let replayed = expect_ok(service.handle_request(checkpoint_request));
    assert_eq!(replayed, checkpoint_receipt);
    assert_eq!(backend.call_count(CallKind::Checkpoint), 1);

    let conflict =
        expect_error(service.handle_request(request("i-checkpoint", &sb, OperationBody::Stop)));
    assert!(matches!(
        conflict,
        RuntimeError::OperationIdConflict { ref op_id, .. } if op_id.as_str() == "i-checkpoint"
    ));
    assert_eq!(backend.call_count(CallKind::Stop), 0);
    let status = expect_status(expect_ok(service.handle_request(request(
        "i-status",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);

    let other_sandbox = handle("sb-other", 1);
    let conflict = expect_error(service.handle_request(request(
        "i-create",
        &other_sandbox,
        OperationBody::Start,
    )));
    assert!(matches!(
        conflict,
        RuntimeError::InvalidState { .. } | RuntimeError::OperationIdConflict { .. }
    ));

    let stop_request = request("i-stop", &sb, OperationBody::Stop);
    let stop_receipt = expect_ok(service.handle_request(stop_request.clone()));
    let replayed = expect_ok(service.handle_request(stop_request));
    assert_eq!(replayed, stop_receipt);
    assert_eq!(backend.call_count(CallKind::Stop), 1);
    assert!(matches!(stop_receipt, Receipt::Lifecycle(_)));
}

#[test]
fn rollback_requires_committed_target() {
    let _guard = serial_guard();
    let dir = TestDir::new("roll");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let sb = handle("sb-roll", 1);
    expect_ok(service.handle_request(create_request("rb-create", &sb, &config)));
    expect_ok(service.handle_request(request("rb-start", &sb, OperationBody::Start)));

    let unknown = CheckpointRef {
        commit: Hash([5; 32]),
        manifest: None,
        generation: 1,
    };
    let error = expect_error(service.handle_request(request(
        "rb-unknown",
        &sb,
        OperationBody::Rollback {
            target: unknown,
            mode: ResumeMode::Inplace,
        },
    )));
    assert!(matches!(
        error,
        RuntimeError::InvalidState {
            state: SandboxState::Running,
            operation: agentvfs::sandbox_runtime::OperationKind::Rollback,
            ..
        }
    ));
    assert_eq!(backend.call_count(CallKind::Rollback), 0);

    let commit1 = expect_checkpoint(expect_ok(service.handle_request(request(
        "rb-ckpt-1",
        &sb,
        OperationBody::Checkpoint,
    ))))
    .commit
    .unwrap();
    let commit2 = expect_checkpoint(expect_ok(service.handle_request(request(
        "rb-ckpt-2",
        &sb,
        OperationBody::Checkpoint,
    ))))
    .commit
    .unwrap();
    assert_ne!(commit1, commit2);

    let target1 = CheckpointRef {
        commit: commit1,
        manifest: None,
        generation: 1,
    };
    let rollback = expect_rollback(expect_ok(service.handle_request(request(
        "rb-1",
        &sb,
        OperationBody::Rollback {
            target: target1.clone(),
            mode: ResumeMode::Inplace,
        },
    ))));
    assert_eq!(rollback.target_commit, commit1);
    let status = expect_status(expect_ok(service.handle_request(request(
        "rb-status-1",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.last_published.unwrap().commit, commit1);

    let wrong_manifest = CheckpointRef {
        commit: commit2,
        manifest: Some(Hash([9; 32])),
        generation: 1,
    };
    let error = expect_error(service.handle_request(request(
        "rb-wrong-manifest",
        &sb,
        OperationBody::Rollback {
            target: wrong_manifest,
            mode: ResumeMode::Inplace,
        },
    )));
    assert!(matches!(
        error,
        RuntimeError::InvalidState {
            operation: agentvfs::sandbox_runtime::OperationKind::Rollback,
            ..
        }
    ));

    let target2 = CheckpointRef {
        commit: commit2,
        manifest: None,
        generation: 1,
    };
    expect_ok(service.handle_request(request(
        "rb-2",
        &sb,
        OperationBody::Rollback {
            target: target2,
            mode: ResumeMode::Inplace,
        },
    )));
    let status = expect_status(expect_ok(service.handle_request(request(
        "rb-status-2",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.last_published.unwrap().commit, commit2);
}

#[test]
fn backend_failure_transitions_to_failed_and_recovers() {
    let _guard = serial_guard();
    let dir = TestDir::new("fail");
    let config = fs_only_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let sb = handle("sb-fail", 1);

    backend.fail_next(
        CallKind::Create,
        RuntimeError::WriterLeaseHeld {
            detail: "store writer locked".into(),
        },
    );
    let error = expect_error(service.handle_request(create_request("bf-create", &sb, &config)));
    assert!(matches!(error, RuntimeError::WriterLeaseHeld { .. }));
    let status = expect_status(expect_ok(service.handle_request(request(
        "bf-status-1",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Failed);
    // The failed Create is not recorded as a replayable operation.
    let error = expect_error(service.handle_request(create_request("bf-create", &sb, &config)));
    assert!(matches!(error, RuntimeError::InvalidState { .. }));
    let report = expect_recovery(expect_ok(service.handle_request(request(
        "bf-recover",
        &sb,
        OperationBody::Recover,
    ))));
    assert!(report.head.is_none());
    let status = expect_status(expect_ok(service.handle_request(request(
        "bf-status-2",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);

    // Checkpoint failure leaves the sandbox Failed; Stop from Failed works.
    let sb2 = handle("sb-fail2", 1);
    expect_ok(service.handle_request(create_request("bf2-create", &sb2, &config)));
    expect_ok(service.handle_request(request("bf2-start", &sb2, OperationBody::Start)));
    backend.fail_next(
        CallKind::Checkpoint,
        RuntimeError::Timeout {
            phase: "checkpoint".into(),
            timeout_ms: 5,
        },
    );
    assert!(matches!(
        expect_error(service.handle_request(request(
            "bf2-checkpoint",
            &sb2,
            OperationBody::Checkpoint
        ))),
        RuntimeError::Timeout { .. }
    ));
    let status = expect_status(expect_ok(service.handle_request(request(
        "bf2-status",
        &sb2,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Failed);
    let stopped = expect_lifecycle(expect_ok(service.handle_request(request(
        "bf2-stop",
        &sb2,
        OperationBody::Stop,
    ))));
    assert_eq!(stopped.state, SandboxState::Stopped);
    let status = expect_status(expect_ok(service.handle_request(request(
        "bf2-status-2",
        &sb2,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);

    // Recover failure from Stopped enters Failed and is retryable.
    let sb3 = handle("sb-fail3", 1);
    expect_ok(service.handle_request(create_request("bf3-create", &sb3, &config)));
    expect_ok(service.handle_request(request("bf3-start", &sb3, OperationBody::Start)));
    expect_ok(service.handle_request(request("bf3-stop", &sb3, OperationBody::Stop)));
    backend.fail_next(
        CallKind::Recover,
        RuntimeError::Timeout {
            phase: "recover".into(),
            timeout_ms: 5,
        },
    );
    assert!(matches!(
        expect_error(service.handle_request(request(
            "bf3-recover-1",
            &sb3,
            OperationBody::Recover
        ))),
        RuntimeError::Timeout { .. }
    ));
    let status = expect_status(expect_ok(service.handle_request(request(
        "bf3-status",
        &sb3,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Failed);
    let report = expect_recovery(expect_ok(service.handle_request(request(
        "bf3-recover-2",
        &sb3,
        OperationBody::Recover,
    ))));
    assert!(report.head.is_none());
    let status = expect_status(expect_ok(service.handle_request(request(
        "bf3-status-2",
        &sb3,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);
}


#[test]
fn failed_start_uses_latest_backend_process_records() {
    let _guard = serial_guard();
    let dir = TestDir::new("start-latest-processes");
    let config = fs_only_config(&dir);
    let shared_serve = TestBackend::self_process_record("serve", "serve");
    let backend = Arc::new(TestBackend::with_processes(vec![shared_serve]));
    let service = open_service(&dir, backend.clone());
    let sandbox = handle("sb-latest-processes", 1);
    expect_ok(service.handle_request(create_request("create", &sandbox, &config)));
    backend.set_start_process_update(Vec::new());
    backend.fail_next(
        CallKind::Start,
        RuntimeError::InvalidRequest {
            reason: "injected start failure".into(),
        },
    );
    assert!(matches!(
        expect_error(service.handle_request(request("start", &sandbox, OperationBody::Start))),
        RuntimeError::InvalidRequest { .. }
    ));
    let state_file = find_state_file(&dir.join("state"));
    let record = agentvfs::sandbox_runtime_process::ProcessStateStore::in_dir(
        state_file.parent().expect("state parent"),
    )
    .read()
    .expect("read latest state")
    .expect("state exists");
    assert!(record.processes.is_empty(), "{:?}", record.processes);
    let status = expect_status(expect_ok(service.handle_request(request(
        "status",
        &sandbox,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Failed);
}
