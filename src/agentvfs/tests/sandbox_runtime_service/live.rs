use std::sync::Arc;
use std::time::Duration;

use agentvfs::hash::Hash;
use agentvfs::sandbox_runtime::sandbox_runtime_service::{RuntimeService, RuntimeServiceConfig};
use agentvfs::sandbox_runtime::{
    CasTruth, CaptureMode, CheckpointRef, CheckpointWatermark, OperationBody,
    PendingArtifactState, PendingLossReason, PendingRecoveryOutcome, PendingState,
    PublishedCheckpoint, Receipt, ResumeMode, RuntimeError, SandboxState, TruthAuthority,
};
use serde_json::Value;

use crate::common::{
    block_state_writes, create_request, expect_checkpoint, expect_error, expect_lifecycle,
    expect_ok, expect_recovery, expect_rollback, expect_status, find_single_process_state_file,
    handle, live_deferred_config, ops_files_for_state_file, request, restore_state_writes,
    serial_guard, test_live_compat, CallKind, LandInjection, LiveInjection, TestBackend, TestDir,
};

fn open_service(dir: &TestDir, backend: Arc<TestBackend>) -> RuntimeService {
    RuntimeService::open(RuntimeServiceConfig {
        state_dir: dir.join("state"),
        backend,
    })
    .expect("open runtime service")
}

fn read_pending_record(state_dir: &std::path::Path) -> Value {
    let state_file = find_single_process_state_file(state_dir);
    let bytes = std::fs::read(&state_file).expect("read state file");
    let value: Value = serde_json::from_slice(&bytes).expect("parse state file");
    value["cache"]["pending"].clone()
}

fn expect_restore_receipt(receipt: Receipt) -> agentvfs::sandbox_runtime::RestoreReceipt {
    match receipt {
        Receipt::Restore(receipt) => receipt,
        other => panic!("expected restore receipt, got {other:?}"),
    }
}

#[test]
fn live_checkpoint_pending_retry_force_land_and_blocked_boundaries() {
    let _guard = serial_guard();
    let dir = TestDir::new("lpend");
    let config = live_deferred_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let sb = handle("sb-live-pending", 1);
    expect_ok(service.handle_request(create_request("l-create", &sb, &config)));
    expect_ok(service.handle_request(request("l-start", &sb, OperationBody::Start)));

    // Root checkpoint then parented Diff (depth 1).
    let root = expect_checkpoint(expect_ok(service.handle_request(request(
        "live-root",
        &sb,
        OperationBody::Checkpoint,
    ))));
    root.validate(CaptureMode::LiveDeferred).unwrap();
    assert_eq!(root.manifest_depth, Some(0));
    assert_eq!(root.state, SandboxState::CapturedLanded);
    assert_eq!(root.watermark, CheckpointWatermark::Published);
    let root_commit = root.commit.unwrap();
    let root_manifest = root.manifest.unwrap();
    let diff = expect_checkpoint(expect_ok(service.handle_request(request(
        "live-diff",
        &sb,
        OperationBody::Checkpoint,
    ))));
    diff.validate(CaptureMode::LiveDeferred).unwrap();
    assert_eq!(diff.manifest_depth, Some(1));
    let diff_commit = diff.commit.unwrap();
    let diff_manifest = diff.manifest.unwrap();

    // Post-fetch publish conflict leaves CapturedPending with a persisted
    // pending operation/tree/expected-old/artifact/VM-state.
    backend.inject_live(LiveInjection::PublishConflict);
    let error = expect_error(service.handle_request(request(
        "live-pub-fail",
        &sb,
        OperationBody::Checkpoint,
    )));
    assert!(matches!(error, RuntimeError::PublishConflict { .. }), "{error:?}");
    let status = expect_status(expect_ok(service.handle_request(request(
        "live-status-pending",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::CapturedPending);
    assert_eq!(status.last_published.as_ref().unwrap().commit, diff_commit);
    let pending = status.pending.clone().expect("pending capture");
    assert_eq!(pending.operation_id.as_str(), "live-pub-fail");
    assert_eq!(pending.state, PendingState::Landed);
    assert_eq!(pending.dirty_fetch, agentvfs::sandbox_runtime::FetchState::Issued);
    let artifact = pending.captured.clone().expect("captured artifact");
    assert_eq!(artifact.operation_id.as_str(), "live-pub-fail");
    assert_eq!(artifact.manifest_depth, 2);
    let persisted = read_pending_record(&dir.join("state"));
    assert_eq!(persisted["operation_id"], serde_json::json!("live-pub-fail"));
    assert_eq!(persisted["state"], serde_json::json!("landed"));
    assert_eq!(persisted["tree"].as_str().unwrap().len(), 64);
    assert!(persisted["expected_old"].as_str().is_some());
    assert_eq!(persisted["manifest"], serde_json::json!(artifact.manifest.to_string()));
    assert_eq!(persisted["vm_paused"], serde_json::json!(false));
    assert_eq!(persisted["shape"]["kind"], serde_json::json!("diff_sparse"));
    assert!(persisted["vmstate"]
        .as_str()
        .unwrap()
        .contains(&artifact.manifest.to_string()));

    // Next checkpoint and in-place rollback are gated by pending.
    let blocked = expect_error(service.handle_request(request(
        "live-blocked-ckpt",
        &sb,
        OperationBody::Checkpoint,
    )));
    assert!(matches!(blocked, RuntimeError::InvalidState { .. }));
    let blocked_rb = expect_error(service.handle_request(request(
        "live-blocked-rb",
        &sb,
        OperationBody::Rollback {
            target: CheckpointRef {
                commit: root_commit,
                manifest: Some(root_manifest),
                generation: 1,
            },
            mode: ResumeMode::Inplace,
        },
    )));
    assert!(matches!(blocked_rb, RuntimeError::InvalidState { .. }));

    // Same op id Land retries the same captured artifact and publishes.
    let land_req = request(
        "live-pub-fail",
        &sb,
        OperationBody::Land {
            artifact: artifact.clone(),
        },
    );
    let land_receipt = expect_checkpoint(expect_ok(service.handle_request(land_req.clone())));
    land_receipt.validate(CaptureMode::LiveDeferred).unwrap();
    assert_eq!(land_receipt.state, SandboxState::CapturedLanded);
    assert_eq!(land_receipt.manifest, Some(artifact.manifest));
    assert_eq!(land_receipt.manifest_depth, Some(2));
    assert_eq!(land_receipt.watermark, CheckpointWatermark::Published);
    assert!(land_receipt.lineage_advanced);
    let land_commit = land_receipt.commit.unwrap();
    let land_calls = backend.call_count(CallKind::Land);
    assert_eq!(land_calls, 1);
    let replayed = expect_checkpoint(expect_ok(service.handle_request(land_req)));
    assert_eq!(replayed, land_receipt);
    assert_eq!(backend.call_count(CallKind::Land), land_calls);
    let status = expect_status(expect_ok(service.handle_request(request(
        "live-status-landed",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert!(status.pending.is_none());
    assert_eq!(status.last_published.as_ref().unwrap().commit, land_commit);
    let commit = root_commit;
    assert_ne!(commit, land_commit);
    let _ = diff_manifest;

    // Explicit force-land resolves a captured pending artifact.
    backend.inject_live(LiveInjection::PostFetchPending { blocked: false });
    let error = expect_error(service.handle_request(request(
        "live-force-op",
        &sb,
        OperationBody::Checkpoint,
    )));
    assert!(matches!(error, RuntimeError::PostFetchUncertain { .. }));
    let status = expect_status(expect_ok(service.handle_request(request(
        "live-status-force-pending",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::CapturedPending);
    let pending = status.pending.clone().unwrap();
    assert_eq!(pending.state, PendingState::Captured);
    let artifact = pending.captured.clone().unwrap();
    let forced = expect_checkpoint(expect_ok(service.handle_request(request(
        "live-force-op",
        &sb,
        OperationBody::ForceLand {
            artifact: artifact.clone(),
        },
    ))));
    forced.validate(CaptureMode::LiveDeferred).unwrap();
    let calls = backend.calls();
    let last_land = calls
        .iter()
        .rev()
        .find(|call| call.kind == CallKind::Land)
        .expect("land call recorded");
    assert!(last_land.force, "ForceLand must reach the backend as force");
    let status = expect_status(expect_ok(service.handle_request(request(
        "live-status-forced",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert!(status.pending.is_none());

    // Retained-capture dirty failure marks blocked boundaries after land.
    backend.inject_live(LiveInjection::PostFetchPending { blocked: true });
    let error = expect_error(service.handle_request(request(
        "live-blocked-op",
        &sb,
        OperationBody::Checkpoint,
    )));
    assert!(matches!(error, RuntimeError::PostFetchUncertain { .. }));
    let persisted = read_pending_record(&dir.join("state"));
    assert_eq!(persisted["blocked_subsequent_boundaries"], serde_json::json!(true));
    let pending_artifact = expect_status(expect_ok(service.handle_request(request(
        "live-status-blocked-pending",
        &sb,
        OperationBody::Status,
    ))))
    .pending
    .unwrap()
    .captured
    .unwrap();
    let blocked_land = expect_checkpoint(expect_ok(service.handle_request(request(
        "live-blocked-op",
        &sb,
        OperationBody::Land {
            artifact: pending_artifact,
        },
    ))));
    assert!(blocked_land.lineage_advanced);
    let blocked_next = expect_error(service.handle_request(request(
        "live-blocked-next",
        &sb,
        OperationBody::Checkpoint,
    )));
    assert!(
        matches!(blocked_next, RuntimeError::InvalidState { ref reason, .. } if reason.contains("blocked")),
        "{blocked_next:?}"
    );
    let last_published = expect_status(expect_ok(service.handle_request(request(
        "live-status-before-restore",
        &sb,
        OperationBody::Status,
    ))))
    .last_published
    .unwrap();
    let restored = expect_restore_receipt(expect_ok(service.handle_request(request(
        "live-restore-unblock",
        &sb,
        OperationBody::Restore {
            target: last_published.clone(),
        },
    ))));
    assert_eq!(restored.state, SandboxState::Running);
    assert_eq!(restored.target_commit, last_published.commit);
    let after = expect_checkpoint(expect_ok(service.handle_request(request(
        "live-after-restore",
        &sb,
        OperationBody::Checkpoint,
    ))));
    after.validate(CaptureMode::LiveDeferred).unwrap();
}

#[test]
fn live_land_failures_stop_restore_resolution_and_land_publish_retry() {
    let _guard = serial_guard();
    let dir = TestDir::new("lland");
    let config = live_deferred_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let sb = handle("sb-live-landfail", 1);
    expect_ok(service.handle_request(create_request("lf-create", &sb, &config)));
    expect_ok(service.handle_request(request("lf-start", &sb, OperationBody::Start)));
    let root = expect_checkpoint(expect_ok(service.handle_request(request(
        "lf-root",
        &sb,
        OperationBody::Checkpoint,
    ))));
    let root_commit = root.commit.unwrap();
    let root_manifest = root.manifest.unwrap();
    let root_ref = CheckpointRef {
        commit: root_commit,
        manifest: Some(root_manifest),
        generation: 1,
    };

    // Land failure marks the capture Lost: land retry refused, restore
    // resolves the pending state while keeping published truth.
    backend.inject_live(LiveInjection::LandFailed);
    let error = expect_error(service.handle_request(request(
        "lf-lost",
        &sb,
        OperationBody::Checkpoint,
    )));
    assert!(matches!(error, RuntimeError::LandFailed { .. }), "{error:?}");
    let status = expect_status(expect_ok(service.handle_request(request(
        "lf-status-lost",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::CapturedPending);
    let pending = status.pending.clone().unwrap();
    assert_eq!(pending.state, PendingState::Lost);
    let artifact = pending.captured.clone().unwrap();
    assert_eq!(
        status.last_published.as_ref().unwrap().commit,
        root_commit
    );
    let land = expect_error(service.handle_request(request(
        "lf-lost",
        &sb,
        OperationBody::Land {
            artifact: artifact.clone(),
        },
    )));
    assert!(matches!(land, RuntimeError::InvalidState { .. }));
    let restored = expect_restore_receipt(expect_ok(service.handle_request(request(
        "lf-restore",
        &sb,
        OperationBody::Restore {
            target: root_ref.clone(),
        },
    ))));
    assert_eq!(restored.target_commit, root_commit);
    let status = expect_status(expect_ok(service.handle_request(request(
        "lf-status-restored",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert!(status.pending.is_none());
    assert_eq!(status.last_published.as_ref().unwrap().commit, root_commit);

    // Land retry with a PublishConflict keeps pending Landed and retries.
    backend.inject_live(LiveInjection::PublishConflict);
    let error = expect_error(service.handle_request(request(
        "lf-pub",
        &sb,
        OperationBody::Checkpoint,
    )));
    assert!(matches!(error, RuntimeError::PublishConflict { .. }));
    let pending = expect_status(expect_ok(service.handle_request(request(
        "lf-status-pub",
        &sb,
        OperationBody::Status,
    ))))
    .pending
    .unwrap();
    let artifact = pending.captured.clone().unwrap();
    backend.inject_land(LandInjection::PublishConflict);
    let error = expect_error(service.handle_request(request(
        "lf-pub",
        &sb,
        OperationBody::Land {
            artifact: artifact.clone(),
        },
    )));
    assert!(matches!(error, RuntimeError::PublishConflict { .. }));
    let status = expect_status(expect_ok(service.handle_request(request(
        "lf-status-pub2",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::CapturedPending);
    assert_eq!(status.pending.unwrap().state, PendingState::Landed);
    let retried = expect_checkpoint(expect_ok(service.handle_request(request(
        "lf-pub",
        &sb,
        OperationBody::Land {
            artifact: artifact.clone(),
        },
    ))));
    retried.validate(CaptureMode::LiveDeferred).unwrap();
    assert_eq!(retried.manifest, Some(artifact.manifest));
    assert!(retried.lineage_advanced);
    let last_committed = retried.commit.unwrap();
    let status = expect_status(expect_ok(service.handle_request(request(
        "lf-status-pub3",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert!(status.pending.is_none());
    assert_eq!(
        status.last_published.as_ref().unwrap().commit,
        last_committed
    );

    // Land retry itself failing marks the pending capture Lost; Stop from
    // CapturedPending with an unretryable pending artifact abandons it.
    backend.inject_live(LiveInjection::PublishConflict);
    let error = expect_error(service.handle_request(request(
        "lf-lost2",
        &sb,
        OperationBody::Checkpoint,
    )));
    assert!(matches!(error, RuntimeError::PublishConflict { .. }));
    let pending = expect_status(expect_ok(service.handle_request(request(
        "lf-status-lost2",
        &sb,
        OperationBody::Status,
    ))))
    .pending
    .unwrap();
    let artifact = pending.captured.unwrap();
    backend.inject_land(LandInjection::LandFailed);
    let error = expect_error(service.handle_request(request(
        "lf-lost2",
        &sb,
        OperationBody::Land {
            artifact: artifact.clone(),
        },
    )));
    assert!(matches!(error, RuntimeError::LandFailed { .. }));
    let status = expect_status(expect_ok(service.handle_request(request(
        "lf-status-lost2b",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.pending.as_ref().unwrap().state, PendingState::Lost);
    let stopped = expect_lifecycle(expect_ok(service.handle_request(request(
        "lf-stop",
        &sb,
        OperationBody::Stop,
    ))));
    assert_eq!(stopped.state, SandboxState::Stopped);
    let status = expect_status(expect_ok(service.handle_request(request(
        "lf-status-stopped",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);
    assert!(status.pending.is_none());
    assert_eq!(
        status.last_published.as_ref().unwrap().commit,
        last_committed
    );
}

#[test]
fn live_resume_fence_pre_fetch_and_post_fetch_no_capture() {
    let _guard = serial_guard();
    let dir = TestDir::new("lfence");
    let config = live_deferred_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let sb = handle("sb-live-fence", 1);
    expect_ok(service.handle_request(create_request("rf-create", &sb, &config)));
    expect_ok(service.handle_request(request("rf-start", &sb, OperationBody::Start)));
    let root = expect_checkpoint(expect_ok(service.handle_request(request(
        "rf-root",
        &sb,
        OperationBody::Checkpoint,
    ))));
    let root_commit = root.commit.unwrap();
    let _root_manifest = root.manifest.unwrap();

    // Pre-fetch root guard rejection with a successful best-effort resume
    // fence returns to Running; the same op id can retry the root.
    backend.inject_live(LiveInjection::GuardRejected {
        resume_fence_ok: true,
    });
    let error = expect_error(service.handle_request(request(
        "rf-guard-retry",
        &sb,
        OperationBody::Checkpoint,
    )));
    assert!(matches!(
        error,
        RuntimeError::SwapProofUnavailable {
            phase: agentvfs::sandbox_runtime::RootProofPhase::PostCapture,
            ..
        }
    ));
    let status = expect_status(expect_ok(service.handle_request(request(
        "rf-status-after-guard",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert!(status.pending.is_none());
    assert_eq!(status.last_published.as_ref().unwrap().commit, root_commit);
    let retry = expect_checkpoint(expect_ok(service.handle_request(request(
        "rf-guard-retry",
        &sb,
        OperationBody::Checkpoint,
    ))));
    retry.validate(CaptureMode::LiveDeferred).unwrap();
    assert!(retry.lineage_advanced);
    assert_eq!(
        expect_status(expect_ok(service.handle_request(request(
            "rf-status-retry",
            &sb,
            OperationBody::Status,
        ))))
        .state,
        SandboxState::Running
    );

    // Pre-fetch failure whose resume fence itself fails transitions Failed.
    backend.inject_live(LiveInjection::GuardRejected {
        resume_fence_ok: false,
    });
    let error = expect_error(service.handle_request(request(
        "rf-guard-fail",
        &sb,
        OperationBody::Checkpoint,
    )));
    assert!(matches!(error, RuntimeError::SwapProofUnavailable { .. }));
    let status = expect_status(expect_ok(service.handle_request(request(
        "rf-status-guard-fail",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Failed);
    assert!(status.pending.is_none());
    let stopped = expect_lifecycle(expect_ok(service.handle_request(request(
        "rf-stop",
        &sb,
        OperationBody::Stop,
    ))));
    assert_eq!(stopped.state, SandboxState::Stopped);

    // Post-fetch failure without a retained capture: Failed, no resume, no
    // lineage advance, published checkpoint recoverable via Restore.
    let sb2 = handle("sb-live-fence2", 1);
    expect_ok(service.handle_request(create_request("rf2-create", &sb2, &config)));
    expect_ok(service.handle_request(request("rf2-start", &sb2, OperationBody::Start)));
    let root2 = expect_checkpoint(expect_ok(service.handle_request(request(
        "rf2-root",
        &sb2,
        OperationBody::Checkpoint,
    ))));
    let commit2 = root2.commit.unwrap();
    let manifest2 = root2.manifest.unwrap();
    backend.inject_live(LiveInjection::PostFetchNoPending);
    let error = expect_error(service.handle_request(request(
        "rf2-post-fail",
        &sb2,
        OperationBody::Checkpoint,
    )));
    assert!(matches!(error, RuntimeError::PostFetchUncertain { .. }));
    let status = expect_status(expect_ok(service.handle_request(request(
        "rf2-status-failed",
        &sb2,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Failed);
    assert!(status.pending.is_none());
    assert_eq!(status.last_published.as_ref().unwrap().commit, commit2);
    let restored = expect_restore_receipt(expect_ok(service.handle_request(request(
        "rf2-restore",
        &sb2,
        OperationBody::Restore {
            target: CheckpointRef {
                commit: commit2,
                manifest: Some(manifest2),
                generation: 1,
            },
        },
    ))));
    assert_eq!(restored.target_commit, commit2);
    let status = expect_status(expect_ok(service.handle_request(request(
        "rf2-status-restored",
        &sb2,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert_eq!(status.last_published.as_ref().unwrap().commit, commit2);
}

#[test]
fn live_restore_receipts_generation_abort_and_failure_cleanup() {
    let _guard = serial_guard();
    let dir = TestDir::new("lrest");
    let config = live_deferred_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = open_service(&dir, backend.clone());
    let sb = handle("sb-live-restore", 1);
    expect_ok(service.handle_request(create_request("lr-create", &sb, &config)));
    expect_ok(service.handle_request(request("lr-start", &sb, OperationBody::Start)));
    let root = expect_checkpoint(expect_ok(service.handle_request(request(
        "lr-root",
        &sb,
        OperationBody::Checkpoint,
    ))));
    let root_commit = root.commit.unwrap();
    let root_manifest = root.manifest.unwrap();
    let diff = expect_checkpoint(expect_ok(service.handle_request(request(
        "lr-diff",
        &sb,
        OperationBody::Checkpoint,
    ))));
    let diff_commit = diff.commit.unwrap();
    let diff_manifest = diff.manifest.unwrap();
    let root_ref = CheckpointRef {
        commit: root_commit,
        manifest: Some(root_manifest),
        generation: 1,
    };
    let diff_ref = CheckpointRef {
        commit: diff_commit,
        manifest: Some(diff_manifest),
        generation: 1,
    };

    // Failure after the old generation stopped/reaped leaves Failed with no
    // pending capture and published truth intact.
    backend.set_restore_failure(Some(RuntimeError::UffdRegistrationFailed {
        detail: "injected restore failure".into(),
    }));
    backend.set_status_outcome(false, Vec::new());
    let error = expect_error(service.handle_request(request(
        "lr-restore-fail",
        &sb,
        OperationBody::Restore {
            target: diff_ref.clone(),
        },
    )));
    assert!(matches!(error, RuntimeError::UffdRegistrationFailed { .. }));
    let status = expect_status(expect_ok(service.handle_request(request(
        "lr-status-failed",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Failed);
    assert!(status.pending.is_none());
    assert_eq!(status.last_published.as_ref().unwrap().commit, diff_commit);

    // Abort before the destructive stop (old generation still running) keeps
    // the sandbox Running with published truth unchanged.
    backend.set_status_outcome(true, Vec::new());
    backend.set_restore_failure(Some(RuntimeError::InvalidRequest {
        reason: "injected pre-stop abort".into(),
    }));
    let error = expect_error(service.handle_request(request(
        "lr-restore-abort",
        &sb,
        OperationBody::Restore {
            target: root_ref.clone(),
        },
    )));
    assert!(matches!(error, RuntimeError::InvalidRequest { .. }));
    let status = expect_status(expect_ok(service.handle_request(request(
        "lr-status-aborted",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Failed);
    // The sandbox was Failed before this restore, so it stays Failed; last
    // published remains the Diff checkpoint.
    assert_eq!(status.last_published.as_ref().unwrap().commit, diff_commit);

    // Successful restore receipt with target/generation/resume token.
    let restored = expect_restore_receipt(expect_ok(service.handle_request(request(
        "lr-restore-ok",
        &sb,
        OperationBody::Restore {
            target: root_ref.clone(),
        },
    ))));
    restored.validate().unwrap();
    assert_eq!(restored.state, SandboxState::Running);
    assert_eq!(restored.target_commit, root_commit);
    assert_eq!(restored.target_manifest, Some(root_manifest));
    assert_eq!(restored.mode, ResumeMode::Restore);
    assert_eq!(restored.generation, 1);
    assert!(!restored.resume_token.as_str().is_empty());
    assert!(restored.timings.stop_us > 0);
    assert!(restored.timings.serve_us > 0);
    assert!(restored.timings.load_us > 0);
    let calls = backend.calls();
    let restore_call = calls
        .iter()
        .rev()
        .find(|call| call.kind == CallKind::Restore)
        .unwrap();
    assert_eq!(restore_call.target_commit, Some(root_commit));
    assert_eq!(restore_call.target_manifest, Some(root_manifest));
    let status = expect_status(expect_ok(service.handle_request(request(
        "lr-status-restored",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert_eq!(status.last_published.as_ref().unwrap().commit, root_commit);
    // Next checkpoint uses the restored memory base depth 0 -> depth 1.
    let after_restore = expect_checkpoint(expect_ok(service.handle_request(request(
        "lr-ckpt-after-restore",
        &sb,
        OperationBody::Checkpoint,
    ))));
    assert_eq!(after_restore.manifest_depth, Some(1));

    // rollback mode=restore shares the restore transaction/receipt shape.
    let rb_restore = expect_rollback(expect_ok(service.handle_request(request(
        "lr-rollback-restore",
        &sb,
        OperationBody::Rollback {
            target: diff_ref.clone(),
            mode: ResumeMode::Restore,
        },
    ))));
    assert_eq!(rb_restore.mode, ResumeMode::Restore);
    assert_eq!(rb_restore.target_commit, diff_commit);
    assert_eq!(rb_restore.target_manifest, Some(diff_manifest));
    assert!(rb_restore.timings.total_us > 0);
    assert_eq!(
        expect_status(expect_ok(service.handle_request(request(
            "lr-status-rb-restore",
            &sb,
            OperationBody::Status,
        ))))
        .last_published
        .unwrap()
        .commit,
        diff_commit
    );

    // In-place rollback carries the target manifest in the backend call.
    let rb_inplace = expect_rollback(expect_ok(service.handle_request(request(
        "lr-rollback-inplace",
        &sb,
        OperationBody::Rollback {
            target: root_ref.clone(),
            mode: ResumeMode::Inplace,
        },
    ))));
    assert_eq!(rb_inplace.mode, ResumeMode::Inplace);
    assert_eq!(rb_inplace.target_commit, root_commit);
    let calls = backend.calls();
    let inplace_call = calls
        .iter()
        .rev()
        .find(|call| call.kind == CallKind::Rollback)
        .unwrap();
    assert_eq!(inplace_call.target_manifest, Some(root_manifest));
}

#[test]
fn live_restart_pending_reconciles_with_cas_truth() {
    let _guard = serial_guard();
    // --- Committed CAS truth resolves pending after restart ---------------
    let dir = TestDir::new("lrst1");
    let config = live_deferred_config(&dir);
    let backend1 = Arc::new(TestBackend::new());
    let service1 = open_service(&dir, backend1.clone());
    let sb = handle("sb-live-restart", 1);
    expect_ok(service1.handle_request(create_request("rs-create", &sb, &config)));
    expect_ok(service1.handle_request(request("rs-start", &sb, OperationBody::Start)));
    let root = expect_checkpoint(expect_ok(service1.handle_request(request(
        "rs-root",
        &sb,
        OperationBody::Checkpoint,
    ))));
    let root_commit = root.commit.unwrap();
    backend1.inject_live(LiveInjection::PublishConflict);
    let error = expect_error(service1.handle_request(request(
        "rs-crash",
        &sb,
        OperationBody::Checkpoint,
    )));
    assert!(matches!(error, RuntimeError::PublishConflict { .. }));
    let pending_value = read_pending_record(&dir.join("state"));
    let pending_manifest: Hash = serde_json::from_value(pending_value["manifest"].clone()).unwrap();
    let pending_tree: Hash = serde_json::from_value(pending_value["tree"].clone()).unwrap();
    let pending_depth: u32 =
        serde_json::from_value(pending_value["manifest_depth"].clone()).unwrap();
    let pending_cap = expect_status(expect_ok(service1.handle_request(request(
        "rs-status-pending",
        &sb,
        OperationBody::Status,
    ))))
    .pending
    .unwrap();
    drop(service1);

    let backend2 = Arc::new(TestBackend::new());
    let publish_commit = Hash([0x5a; 32]);
    backend2.set_cas_truth(CasTruth {
        branch: "main".into(),
        head: Some(publish_commit),
        published: vec![
            PublishedCheckpoint {
                commit: root_commit,
                tree: Hash([0x11; 32]),
                manifest: Some(Hash([0x22; 32])),
                manifest_depth: Some(0),
                runtime_snapshot_ref: Some(Hash([0x22; 32])),
                runtime_compat: Some(test_live_compat(&config)),
            },
            PublishedCheckpoint {
                commit: publish_commit,
                tree: pending_tree,
                manifest: Some(pending_manifest),
                manifest_depth: Some(pending_depth),
                runtime_snapshot_ref: Some(pending_manifest),
                runtime_compat: Some(test_live_compat(&config)),
            },
        ],
        durable_manifests: vec![Hash([0x22; 32]), pending_manifest],
    });
    let service2 = open_service(&dir, backend2);
    let status = expect_status(expect_ok(service2.handle_request(request(
        "rs-status-after-restart",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Failed);
    let pending = status.pending.clone().expect("pending survives restart");
    assert_eq!(pending.operation_id.as_str(), "rs-crash");
    assert_eq!(pending.state, PendingState::Landed);
    assert_eq!(pending.captured.unwrap().manifest, pending_manifest);
    let report = expect_recovery(expect_ok(service2.handle_request(request(
        "rs-recover",
        &sb,
        OperationBody::Recover,
    ))));
    assert_eq!(report.committed_truth, TruthAuthority::Cas);
    assert!(!report.lineage_advanced);
    assert!(!report.fabricated_publication);
    assert_eq!(
        report.pending,
        PendingRecoveryOutcome::Committed {
            commit: publish_commit,
            manifest: pending_manifest,
        }
    );
    let status = expect_status(expect_ok(service2.handle_request(request(
        "rs-status-recovered",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);
    assert!(status.pending.is_none());
    assert_eq!(status.last_published.as_ref().unwrap().commit, publish_commit);
    assert_eq!(
        status.last_published.as_ref().unwrap().manifest,
        Some(pending_manifest)
    );
    let _ = pending_cap;

    // --- Retryable pending after restart keeps the artifact and requires
    //     restore/stop resolution (never invalidate-and-continue) -----------
    let dir2 = TestDir::new("lrst2");
    let config2 = live_deferred_config(&dir2);
    let backend_a = Arc::new(TestBackend::new());
    let service_a = open_service(&dir2, backend_a.clone());
    let sb2 = handle("sb-live-restart2", 1);
    expect_ok(service_a.handle_request(create_request("rr-create", &sb2, &config2)));
    expect_ok(service_a.handle_request(request("rr-start", &sb2, OperationBody::Start)));
    let base = expect_checkpoint(expect_ok(service_a.handle_request(request(
        "rr-root",
        &sb2,
        OperationBody::Checkpoint,
    ))));
    let base_commit = base.commit.unwrap();
    let base_manifest = base.manifest.unwrap();
    backend_a.inject_live(LiveInjection::PostFetchPending { blocked: false });
    let error = expect_error(service_a.handle_request(request(
        "rr-crash",
        &sb2,
        OperationBody::Checkpoint,
    )));
    assert!(matches!(error, RuntimeError::PostFetchUncertain { .. }));
    drop(service_a);
    let backend_b = Arc::new(TestBackend::new());
    backend_b.set_pending_artifact_recovery(Some(PendingArtifactState::ValidatedLandedManifest));
    backend_b.set_cas_truth(CasTruth {
        branch: "main".into(),
        head: Some(base_commit),
        published: vec![PublishedCheckpoint {
            commit: base_commit,
            tree: base.tree_root,
            manifest: Some(base_manifest),
            manifest_depth: Some(0),
            runtime_snapshot_ref: Some(base_manifest),
            runtime_compat: Some(test_live_compat(&config2)),
        }],
        durable_manifests: vec![base_manifest],
    });
    let service_b = open_service(&dir2, backend_b);
    let report = expect_recovery(expect_ok(service_b.handle_request(request(
        "rr-recover",
        &sb2,
        OperationBody::Recover,
    ))));
    assert!(matches!(
        report.pending,
        PendingRecoveryOutcome::Retryable { ref operation_id, .. } if operation_id.as_str() == "rr-crash"
    ));
    let status = expect_status(expect_ok(service_b.handle_request(request(
        "rr-status",
        &sb2,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);
    let pending = status.pending.clone().expect("retryable pending kept");
    assert_eq!(pending.state, PendingState::Uncertain);
    assert_eq!(pending.captured.unwrap().manifest_depth, 1);
    let stopped_err = expect_error(service_b.handle_request(request(
        "rr-stop-blocked",
        &sb2,
        OperationBody::Stop,
    )));
    assert!(matches!(stopped_err, RuntimeError::InvalidState { .. }));
    let restored = expect_restore_receipt(expect_ok(service_b.handle_request(request(
        "rr-restore",
        &sb2,
        OperationBody::Restore {
            target: CheckpointRef {
                commit: base_commit,
                manifest: Some(base_manifest),
                generation: 1,
            },
        },
    ))));
    assert_eq!(restored.target_commit, base_commit);
    let status = expect_status(expect_ok(service_b.handle_request(request(
        "rr-status-restored",
        &sb2,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert!(status.pending.is_none());

    // --- Lost pending after restart requires stop/restore/new safe root ----
    let dir3 = TestDir::new("lrst3");
    let config3 = live_deferred_config(&dir3);
    let backend_c = Arc::new(TestBackend::new());
    let service_c = open_service(&dir3, backend_c.clone());
    let sb3 = handle("sb-live-restart3", 1);
    expect_ok(service_c.handle_request(create_request("rl-create", &sb3, &config3)));
    expect_ok(service_c.handle_request(request("rl-start", &sb3, OperationBody::Start)));
    backend_c.inject_live(LiveInjection::LandFailed);
    let error = expect_error(service_c.handle_request(request(
        "rl-crash",
        &sb3,
        OperationBody::Checkpoint,
    )));
    assert!(matches!(error, RuntimeError::LandFailed { .. }));
    drop(service_c);
    let backend_d = Arc::new(TestBackend::new());
    let service_d = open_service(&dir3, backend_d);
    let report = expect_recovery(expect_ok(service_d.handle_request(request(
        "rl-recover",
        &sb3,
        OperationBody::Recover,
    ))));
    assert!(matches!(
        report.pending,
        PendingRecoveryOutcome::StopRestoreOrNewSafeRoot {
            reason: PendingLossReason::Lost
        }
    ));
    let status = expect_status(expect_ok(service_d.handle_request(request(
        "rl-status",
        &sb3,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);
    assert_eq!(status.pending.unwrap().state, PendingState::Lost);
    // A new swap-safe generation starts clean; the lost pending generation
    // never continues.
    let next_gen = handle("sb-live-restart3", 2);
    expect_ok(service_d.handle_request(create_request("rl-new-create", &next_gen, &config3)));
    expect_ok(service_d.handle_request(request("rl-new-start", &next_gen, OperationBody::Start)));
    let status = expect_status(expect_ok(service_d.handle_request(request(
        "rl-status-new",
        &next_gen,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Running);
    assert!(status.pending.is_none());
}

fn read_state_cache(state_dir: &std::path::Path) -> Value {
    let state_file = find_single_process_state_file(state_dir);
    let bytes = std::fs::read(&state_file).expect("read state file");
    let value: Value = serde_json::from_slice(&bytes).expect("parse state file");
    value["cache"].clone()
}

#[test]
fn live_publish_commit_faults_fence_failed_until_cas_reconcile() {
    let _guard = serial_guard();
    // --- State-write fault after live publish -----------------------------
    let dir = TestDir::new("lpubstate");
    let config = live_deferred_config(&dir);
    let backend = Arc::new(TestBackend::new());
    let service = Arc::new(open_service(&dir, backend.clone()));
    let sb = handle("sb-live-pub-state", 1);
    expect_ok(service.handle_request(create_request("ps-create", &sb, &config)));
    expect_ok(service.handle_request(request("ps-start", &sb, OperationBody::Start)));
    let root = expect_checkpoint(expect_ok(service.handle_request(request(
        "ps-root",
        &sb,
        OperationBody::Checkpoint,
    ))));
    let root_commit = root.commit.unwrap();
    let state_dir = dir.join("state");

    let gate = backend.block_live_after_observer();
    let worker_service = Arc::clone(&service);
    let worker_sb = sb.clone();
    let worker = std::thread::spawn(move || {
        worker_service.handle_request(request(
            "ps-diff",
            &worker_sb,
            OperationBody::Checkpoint,
        ))
    });
    assert!(gate.wait_entered(Duration::from_secs(3)));
    let state_file = find_single_process_state_file(&state_dir);
    let backup = block_state_writes(&state_file);
    gate.release();
    let error = expect_error(worker.join().expect("checkpoint worker joins"));
    assert!(matches!(error, RuntimeError::InvalidRequest { .. }), "{error:?}");
    assert_eq!(backend.call_count(CallKind::Checkpoint), 2);

    // In-memory fence while state writes are still blocked: Failed with the
    // landed pending artifact, so the next checkpoint is rejected.
    let blocked = expect_error(service.handle_request(request(
        "ps-blocked-ckpt",
        &sb,
        OperationBody::Checkpoint,
    )));
    assert!(matches!(blocked, RuntimeError::InvalidState { .. }), "{blocked:?}");

    restore_state_writes(&state_file, &backup);
    let status = expect_status(expect_ok(service.handle_request(request(
        "ps-status-fenced",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Failed);
    let pending = status.pending.clone().expect("landed pending retained");
    assert_eq!(pending.operation_id.as_str(), "ps-diff");
    assert_eq!(pending.state, PendingState::Landed);
    let published_commit = status
        .last_published
        .as_ref()
        .expect("published commit retained in fence")
        .commit;
    assert_ne!(published_commit, root_commit);
    let cache = read_state_cache(&state_dir);
    assert_eq!(cache["state"], serde_json::json!("failed"));
    assert_eq!(cache["pending"]["state"], serde_json::json!("landed"));
    // Old-parent continuation is impossible while the fence is installed.
    let blocked = expect_error(service.handle_request(request(
        "ps-blocked-after-status",
        &sb,
        OperationBody::Checkpoint,
    )));
    assert!(matches!(blocked, RuntimeError::InvalidState { .. }), "{blocked:?}");

    let report = expect_recovery(expect_ok(service.handle_request(request(
        "ps-recover",
        &sb,
        OperationBody::Recover,
    ))));
    assert_eq!(report.head, Some(published_commit));
    assert!(matches!(
        report.pending,
        PendingRecoveryOutcome::Committed { commit, .. } if commit == published_commit
    ));
    let status = expect_status(expect_ok(service.handle_request(request(
        "ps-status-recovered",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);
    assert!(status.pending.is_none());
    assert_eq!(
        status.last_published.as_ref().unwrap().commit,
        published_commit
    );
    let blocked = expect_error(service.handle_request(request(
        "ps-checkpoint-after-recover",
        &sb,
        OperationBody::Checkpoint,
    )));
    assert!(matches!(blocked, RuntimeError::InvalidState { .. }), "{blocked:?}");

    // --- Ops-record fault after live publish ------------------------------
    let dir2 = TestDir::new("lpubops");
    let config2 = live_deferred_config(&dir2);
    let backend2 = Arc::new(TestBackend::new());
    let service2 = Arc::new(open_service(&dir2, backend2.clone()));
    let sb2 = handle("sb-live-pub-ops", 1);
    expect_ok(service2.handle_request(create_request("po-create", &sb2, &config2)));
    expect_ok(service2.handle_request(request("po-start", &sb2, OperationBody::Start)));
    let root2 = expect_checkpoint(expect_ok(service2.handle_request(request(
        "po-root",
        &sb2,
        OperationBody::Checkpoint,
    ))));
    let root2_commit = root2.commit.unwrap();
    let state_file2 = find_single_process_state_file(&dir2.join("state"));
    let slot_dir2 = state_file2.parent().unwrap().to_path_buf();
    let gate2 = backend2.block_live_after_observer();
    let worker_service2 = Arc::clone(&service2);
    let worker_sb2 = sb2.clone();
    let worker2 = std::thread::spawn(move || {
        worker_service2.handle_request(request(
            "po-diff",
            &worker_sb2,
            OperationBody::Checkpoint,
        ))
    });
    assert!(gate2.wait_entered(Duration::from_secs(3)));
    let ops_backup = slot_dir2.join("ops.bak");
    let ops_before = ops_files_for_state_file(&state_file2).len();
    std::fs::rename(slot_dir2.join("ops"), &ops_backup).expect("backup ops dir");
    std::fs::write(slot_dir2.join("ops"), b"block-ops").expect("block ops path");
    gate2.release();
    let error = expect_error(worker2.join().expect("checkpoint worker joins"));
    assert!(matches!(error, RuntimeError::InvalidRequest { .. }), "{error:?}");
    assert_eq!(backend2.call_count(CallKind::Checkpoint), 2);

    // Repair the ops path; no operation record was left for the failed op.
    std::fs::remove_file(slot_dir2.join("ops")).expect("remove blocked ops");
    std::fs::rename(&ops_backup, slot_dir2.join("ops")).expect("restore ops dir");
    assert_eq!(ops_files_for_state_file(&state_file2).len(), ops_before);

    let status2 = expect_status(expect_ok(service2.handle_request(request(
        "po-status-fenced",
        &sb2,
        OperationBody::Status,
    ))));
    assert_eq!(status2.state, SandboxState::Failed);
    let pending2 = status2.pending.clone().expect("landed pending retained");
    assert_eq!(pending2.operation_id.as_str(), "po-diff");
    assert_eq!(pending2.state, PendingState::Landed);
    let published2 = status2
        .last_published
        .as_ref()
        .expect("published commit retained in fence")
        .commit;
    assert_ne!(published2, root2_commit);
    let blocked2 = expect_error(service2.handle_request(request(
        "po-blocked-ckpt",
        &sb2,
        OperationBody::Checkpoint,
    )));
    assert!(matches!(blocked2, RuntimeError::InvalidState { .. }), "{blocked2:?}");
    let report2 = expect_recovery(expect_ok(service2.handle_request(request(
        "po-recover",
        &sb2,
        OperationBody::Recover,
    ))));
    assert_eq!(report2.head, Some(published2));
    let status2 = expect_status(expect_ok(service2.handle_request(request(
        "po-status-recovered",
        &sb2,
        OperationBody::Status,
    ))));
    assert_eq!(status2.state, SandboxState::Stopped);
    assert!(status2.pending.is_none());
    assert_eq!(status2.last_published.as_ref().unwrap().commit, published2);
}

#[test]
fn live_restore_commit_faults_fence_failed_until_recover() {
    let _guard = serial_guard();
    for (label, ops_fault) in [("ops", true), ("state", false)] {
        let dir = TestDir::new(&format!("lrestfault-{label}"));
        let config = live_deferred_config(&dir);
        let backend = Arc::new(TestBackend::new());
        let service = Arc::new(open_service(&dir, backend.clone()));
        let sandbox_id = format!("sb-live-restore-fault-{label}");
        let sb = handle(&sandbox_id, 1);
        expect_ok(service.handle_request(create_request(&format!("{label}-create"), &sb, &config)));
        expect_ok(service.handle_request(request(
            &format!("{label}-start"),
            &sb,
            OperationBody::Start,
        )));
        let root = expect_checkpoint(expect_ok(service.handle_request(request(
            &format!("{label}-root"),
            &sb,
            OperationBody::Checkpoint,
        ))));
        let root_commit = root.commit.unwrap();
        let root_manifest = root.manifest.unwrap();
        let root_ref = CheckpointRef {
            commit: root_commit,
            manifest: Some(root_manifest),
            generation: 1,
        };
        let diff = expect_checkpoint(expect_ok(service.handle_request(request(
            &format!("{label}-diff"),
            &sb,
            OperationBody::Checkpoint,
        ))));
        let diff_commit = diff.commit.unwrap();
        let state_dir = dir.join("state");
        let state_file = find_single_process_state_file(&state_dir);
        let slot_dir = state_file.parent().unwrap().to_path_buf();
        let ops_files_before = ops_files_for_state_file(&state_file).len();

        let gate = backend.block_next(CallKind::Restore, Some(&sandbox_id));
        let worker_service = Arc::clone(&service);
        let worker_sb = sb.clone();
        let worker_target = root_ref.clone();
        let worker = std::thread::spawn(move || {
            worker_service.handle_request(request(
                "lf-restore",
                &worker_sb,
                OperationBody::Restore {
                    target: worker_target,
                },
            ))
        });
        assert!(gate.wait_entered(Duration::from_secs(3)));
        let (ops_backup, state_backup) = if ops_fault {
            let ops_backup = slot_dir.join("ops.bak");
            std::fs::rename(slot_dir.join("ops"), &ops_backup).expect("backup ops");
            std::fs::write(slot_dir.join("ops"), b"block-ops").expect("block ops");
            (Some(ops_backup), None)
        } else {
            (None, Some(block_state_writes(&state_file)))
        };
        gate.release();
        let error = expect_error(worker.join().expect("restore worker joins"));
        assert!(matches!(error, RuntimeError::InvalidRequest { .. }), "{label}: {error:?}");
        assert_eq!(backend.call_count(CallKind::Restore), 1);

        if let Some(ops_backup) = ops_backup {
            std::fs::remove_file(slot_dir.join("ops")).expect("repair ops path");
            std::fs::rename(&ops_backup, slot_dir.join("ops")).expect("restore ops dir");
            assert_eq!(ops_files_for_state_file(&state_file).len(), ops_files_before);
        }
        if let Some(state_backup) = state_backup {
            restore_state_writes(&state_file, &state_backup);
        }

        let status = expect_status(expect_ok(service.handle_request(request(
            &format!("{label}-status-fenced"),
            &sb,
            OperationBody::Status,
        ))));
        assert_eq!(status.state, SandboxState::Failed, "{label}");
        assert!(status.pending.is_none(), "{label}");
        assert_eq!(
            status.last_published.as_ref().unwrap().commit,
            root_commit,
            "{label}"
        );
        let cache = read_state_cache(&state_dir);
        assert_eq!(cache["state"], serde_json::json!("failed"), "{label}");
        assert!(cache.get("memory_base").is_none(), "{label}: {cache}");
        // Fenced restore blocks a new checkpoint until reconciliation.
        let blocked = expect_error(service.handle_request(request(
            &format!("{label}-blocked-ckpt"),
            &sb,
            OperationBody::Checkpoint,
        )));
        assert!(matches!(blocked, RuntimeError::InvalidState { .. }), "{label}: {blocked:?}");

        let report = expect_recovery(expect_ok(service.handle_request(request(
            &format!("{label}-recover"),
            &sb,
            OperationBody::Recover,
        ))));
        assert_eq!(report.head, Some(root_commit), "{label}");
        assert!(matches!(report.pending, PendingRecoveryOutcome::None), "{label}");
        let status = expect_status(expect_ok(service.handle_request(request(
            &format!("{label}-status-recovered"),
            &sb,
            OperationBody::Status,
        ))));
        assert_eq!(status.state, SandboxState::Stopped, "{label}");
        assert!(status.pending.is_none(), "{label}");
        assert_eq!(status.last_published.as_ref().unwrap().commit, root_commit);
        // Explicit restore after reconciliation runs from the CAS truth.
        let restored = expect_restore_receipt(expect_ok(service.handle_request(request(
            &format!("{label}-restore-after-recover"),
            &sb,
            OperationBody::Restore {
                target: root_ref.clone(),
            },
        ))));
        assert_eq!(restored.target_commit, root_commit);
        assert_ne!(root_commit, diff_commit);
        let next = expect_checkpoint(expect_ok(service.handle_request(request(
            &format!("{label}-ckpt-after-restore"),
            &sb,
            OperationBody::Checkpoint,
        ))));
        assert_eq!(next.manifest_depth, Some(1), "{label}");
    }
}

#[test]
fn live_land_from_stopped_after_restart_recover_keeps_stopped_and_publishes() {
    let _guard = serial_guard();
    let dir = TestDir::new("llandstopped");
    let config = live_deferred_config(&dir);
    let backend_a = Arc::new(TestBackend::new());
    let service_a = open_service(&dir, backend_a.clone());
    let sb = handle("sb-land-stopped", 1);
    expect_ok(service_a.handle_request(create_request("ls-create", &sb, &config)));
    expect_ok(service_a.handle_request(request("ls-start", &sb, OperationBody::Start)));
    let root = expect_checkpoint(expect_ok(service_a.handle_request(request(
        "ls-root",
        &sb,
        OperationBody::Checkpoint,
    ))));
    let root_commit = root.commit.unwrap();
    let root_manifest = root.manifest.unwrap();
    backend_a.inject_live(LiveInjection::PostFetchPending { blocked: false });
    let error = expect_error(service_a.handle_request(request(
        "ls-crash",
        &sb,
        OperationBody::Checkpoint,
    )));
    assert!(matches!(error, RuntimeError::PostFetchUncertain { .. }), "{error:?}");
    drop(service_a);

    let backend_b = Arc::new(TestBackend::new());
    backend_b.set_pending_artifact_recovery(Some(PendingArtifactState::ValidatedLandedManifest));
    backend_b.set_cas_truth(CasTruth {
        branch: "main".into(),
        head: Some(root_commit),
        published: vec![PublishedCheckpoint {
            commit: root_commit,
            tree: root.tree_root,
            manifest: Some(root_manifest),
            manifest_depth: Some(0),
            runtime_snapshot_ref: Some(root_manifest),
            runtime_compat: Some(test_live_compat(&config)),
        }],
        durable_manifests: vec![root_manifest],
    });
    let service_b = open_service(&dir, backend_b.clone());
    let report = expect_recovery(expect_ok(service_b.handle_request(request(
        "ls-recover",
        &sb,
        OperationBody::Recover,
    ))));
    assert!(matches!(
        report.pending,
        PendingRecoveryOutcome::Retryable { ref operation_id, .. } if operation_id.as_str() == "ls-crash"
    ));
    let status = expect_status(expect_ok(service_b.handle_request(request(
        "ls-status",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);
    let pending = status.pending.clone().expect("retryable pending kept");
    assert_eq!(pending.state, PendingState::Uncertain);
    let artifact = pending.captured.clone().expect("artifact");
    let land = expect_checkpoint(expect_ok(service_b.handle_request(request(
        "ls-crash",
        &sb,
        OperationBody::Land {
            artifact,
        },
    ))));
    assert_eq!(land.state, SandboxState::CapturedLanded);
    assert_eq!(land.watermark, CheckpointWatermark::Published);
    let status = expect_status(expect_ok(service_b.handle_request(request(
        "ls-status-landed",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);
    assert!(status.pending.is_none());
    assert_eq!(
        status.last_published.as_ref().unwrap().commit,
        land.commit.unwrap()
    );
}

#[test]
fn live_recover_artifact_truth_classification_and_live_capture_preservation() {
    let _guard = serial_guard();

    // --- Absent artifact metadata must not be classified Retryable --------
    let dir = TestDir::new("lrecovmissing");
    let config = live_deferred_config(&dir);
    let backend_a = Arc::new(TestBackend::new());
    let service_a = open_service(&dir, backend_a.clone());
    let sb = handle("sb-live-recov-missing", 1);
    expect_ok(service_a.handle_request(create_request("rm-create", &sb, &config)));
    expect_ok(service_a.handle_request(request("rm-start", &sb, OperationBody::Start)));
    backend_a.inject_live(LiveInjection::PostFetchPending { blocked: false });
    let error = expect_error(service_a.handle_request(request(
        "rm-pending",
        &sb,
        OperationBody::Checkpoint,
    )));
    assert!(matches!(error, RuntimeError::PostFetchUncertain { .. }), "{error:?}");
    drop(service_a);
    let backend_b = Arc::new(TestBackend::new());
    let service_b = open_service(&dir, backend_b);
    let report = expect_recovery(expect_ok(service_b.handle_request(request(
        "rm-recover",
        &sb,
        OperationBody::Recover,
    ))));
    assert_eq!(
        report.pending,
        PendingRecoveryOutcome::StopRestoreOrNewSafeRoot {
            reason: PendingLossReason::MissingArtifact,
        }
    );
    let status = expect_status(expect_ok(service_b.handle_request(request(
        "rm-status",
        &sb,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);
    let pending = status.pending.expect("pending recorded as Lost");
    assert_eq!(pending.state, PendingState::Lost);
    let artifact = pending.captured.expect("artifact metadata");
    let error = expect_error(service_b.handle_request(request(
        "rm-pending",
        &sb,
        OperationBody::Land {
            artifact,
        },
    )));
    assert!(matches!(error, RuntimeError::InvalidState { .. }), "{error:?}");

    // --- Live retained capture stays Retryable and preserves release state
    let dir2 = TestDir::new("lrecovlive");
    let config2 = live_deferred_config(&dir2);
    let backend_c = Arc::new(TestBackend::new());
    let service_c = open_service(&dir2, backend_c.clone());
    let sb2 = handle("sb-live-recov-live", 1);
    expect_ok(service_c.handle_request(create_request("rlv-create", &sb2, &config2)));
    expect_ok(service_c.handle_request(request("rlv-start", &sb2, OperationBody::Start)));
    backend_c.inject_live(LiveInjection::PostFetchPending { blocked: false });
    let error = expect_error(service_c.handle_request(request(
        "rlv-pending",
        &sb2,
        OperationBody::Checkpoint,
    )));
    assert!(matches!(error, RuntimeError::PostFetchUncertain { .. }), "{error:?}");
    drop(service_c);
    let backend_d = Arc::new(TestBackend::new());
    backend_d.set_pending_artifact_recovery(Some(PendingArtifactState::LiveRetainedCapture));
    let service_d = open_service(&dir2, backend_d);
    let report = expect_recovery(expect_ok(service_d.handle_request(request(
        "rlv-recover",
        &sb2,
        OperationBody::Recover,
    ))));
    assert!(matches!(
        report.pending,
        PendingRecoveryOutcome::Retryable { ref operation_id, .. }
            if operation_id.as_str() == "rlv-pending"
    ));
    let status = expect_status(expect_ok(service_d.handle_request(request(
        "rlv-status",
        &sb2,
        OperationBody::Status,
    ))));
    assert_eq!(status.state, SandboxState::Stopped);
    let pending = status.pending.expect("retryable pending");
    assert_eq!(pending.state, PendingState::Uncertain);
    let cache = read_state_cache(&dir2.join("state"));
    assert_eq!(cache["pending"]["capture_retained"], serde_json::json!(true));
    assert_eq!(cache["pending"]["vm_paused"], serde_json::json!(true));
    assert_eq!(cache["pending"]["vm_resumed"], serde_json::json!(false));
    assert_eq!(cache["pending"]["guest_released"], serde_json::json!(false));
}
