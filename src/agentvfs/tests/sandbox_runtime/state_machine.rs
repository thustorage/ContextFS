use agentvfs::commit::RuntimeCompat;
use agentvfs::sandbox_runtime::{
    plan_operation, CaptureMode, CapturedArtifactRef, CheckpointReceipt, CheckpointRef,
    CheckpointTimings, CheckpointWatermark, ChildForkOutcome, ChildForkResult, CleanupPolicy,
    FamilyServeIdentity, FetchState, ForkReceipt, LandReceipt, OperationBody, OperationContext,
    OperationId, OperationKind, PendingCapture, PendingState, Receipt, RecoveryTimings,
    RestoreReceipt, ResumeMode, ResumeToken, RollbackReceipt, RuntimeError, RuntimeRequest,
    SandboxHandle, SandboxId, SandboxState, StateTransition, StoreConsistent, SwapProofFailure,
    SwapProofSource, MAX_PARENT_CHAIN_DEPTH, RUNTIME_PROTOCOL_VERSION,
};
use serde_json::json;

use crate::common::{hash, read_fixture};

fn handle(generation: u64) -> SandboxHandle {
    SandboxHandle {
        sandbox_id: SandboxId::new("sb-1").unwrap(),
        generation,
    }
}

fn operation_id() -> OperationId {
    OperationId::new("op-1").unwrap()
}

fn request(body: OperationBody) -> RuntimeRequest {
    RuntimeRequest {
        protocol_version: RUNTIME_PROTOCOL_VERSION,
        op_id: operation_id(),
        sandbox: handle(1),
        body,
    }
}

fn checkpoint_ref(commit: u8, manifest: Option<u8>) -> CheckpointRef {
    CheckpointRef {
        commit: hash(commit),
        manifest: manifest.map(hash),
        generation: 1,
    }
}

fn artifact(operation_id: &str, manifest: u8, depth: u32) -> CapturedArtifactRef {
    CapturedArtifactRef {
        operation_id: OperationId::new(operation_id).unwrap(),
        manifest: hash(manifest),
        manifest_depth: depth,
    }
}

fn pending_capture(state: PendingState, captured: Option<CapturedArtifactRef>) -> PendingCapture {
    PendingCapture {
        operation_id: OperationId::new("op-7").unwrap(),
        state,
        dirty_fetch: FetchState::Issued,
        captured,
        dirty_parent: Some(hash(2)),
    }
}

fn live_config() -> agentvfs::sandbox_runtime::RuntimeConfigV1 {
    agentvfs::sandbox_runtime::parse_v1_config_str(&read_fixture("config_v1_live_deferred.json"))
        .unwrap()
}

fn context<'a>(
    state: SandboxState,
    capture_mode: CaptureMode,
    pending: Option<&'a PendingCapture>,
    committed: &'a [CheckpointRef],
) -> OperationContext<'a> {
    OperationContext {
        state,
        capture_mode,
        pending,
        committed_checkpoints: committed,
        busy: false,
    }
}

#[test]
fn lifecycle_transitions_match_state_machine() {
    let committed = [checkpoint_ref(1, Some(2))];
    let ctx = context(SandboxState::Created, CaptureMode::LiveDeferred, None, &[]);
    assert_eq!(
        plan_operation(
            &ctx,
            &request(OperationBody::Create {
                config: Box::new(live_config())
            })
        )
        .unwrap(),
        StateTransition {
            kind: OperationKind::Create,
            from: SandboxState::Created,
            to: SandboxState::Preparing,
            mutates: true,
        }
    );

    let ctx = context(
        SandboxState::Preparing,
        CaptureMode::LiveDeferred,
        None,
        &[],
    );
    assert_eq!(
        plan_operation(&ctx, &request(OperationBody::Start))
            .unwrap()
            .to,
        SandboxState::Running
    );

    let ctx = context(SandboxState::Running, CaptureMode::LiveDeferred, None, &[]);
    assert_eq!(
        plan_operation(&ctx, &request(OperationBody::Checkpoint))
            .unwrap()
            .to,
        SandboxState::Checkpointing
    );

    let pending = pending_capture(PendingState::Captured, Some(artifact("op-7", 3, 1)));
    let ctx = context(
        SandboxState::CapturedPending,
        CaptureMode::LiveDeferred,
        Some(&pending),
        &[],
    );
    assert_eq!(
        plan_operation(
            &ctx,
            &request(OperationBody::Land {
                artifact: artifact("op-7", 3, 1),
            })
        )
        .unwrap()
        .to,
        SandboxState::CapturedLanded
    );

    let ctx = context(
        SandboxState::Running,
        CaptureMode::LiveDeferred,
        None,
        &committed,
    );
    assert_eq!(
        plan_operation(
            &ctx,
            &request(OperationBody::Rollback {
                target: checkpoint_ref(1, Some(2)),
                mode: ResumeMode::Inplace,
            })
        )
        .unwrap()
        .to,
        SandboxState::Restoring
    );
    assert_eq!(
        plan_operation(
            &ctx,
            &request(OperationBody::Restore {
                target: checkpoint_ref(1, Some(2)),
            })
        )
        .unwrap()
        .to,
        SandboxState::Restoring
    );

    let forked = plan_operation(
        &ctx,
        &request(OperationBody::Fork {
            parent: checkpoint_ref(1, Some(2)),
            children: vec![handle(1)],
        }),
    )
    .unwrap();
    assert_eq!(forked.to, SandboxState::Forking);
    assert_eq!(forked.kind, OperationKind::Fork);

    assert_eq!(
        plan_operation(&ctx, &request(OperationBody::Stop))
            .unwrap()
            .to,
        SandboxState::Stopping
    );

    let ctx = context(
        SandboxState::Checkpointing,
        CaptureMode::LiveDeferred,
        None,
        &[],
    );
    assert_eq!(
        plan_operation(&ctx, &request(OperationBody::Kill))
            .unwrap()
            .to,
        SandboxState::Stopping
    );

    let ctx = context(SandboxState::Failed, CaptureMode::LiveDeferred, None, &[]);
    assert_eq!(
        plan_operation(&ctx, &request(OperationBody::Recover))
            .unwrap()
            .to,
        SandboxState::Stopped
    );
}

#[test]
fn cross_state_operations_are_rejected() {
    let committed = [checkpoint_ref(1, Some(2))];
    let cases: Vec<(SandboxState, OperationBody, CaptureMode)> = vec![
        (
            SandboxState::Created,
            OperationBody::Checkpoint,
            CaptureMode::LiveDeferred,
        ),
        (
            SandboxState::Running,
            OperationBody::Start,
            CaptureMode::LiveDeferred,
        ),
        (
            SandboxState::Running,
            OperationBody::Land {
                artifact: artifact("op-7", 3, 1),
            },
            CaptureMode::LiveDeferred,
        ),
        (
            SandboxState::Running,
            OperationBody::Rollback {
                target: checkpoint_ref(9, Some(9)),
                mode: ResumeMode::Inplace,
            },
            CaptureMode::LiveDeferred,
        ),
        (
            SandboxState::Running,
            OperationBody::Fork {
                parent: checkpoint_ref(9, Some(9)),
                children: vec![handle(1)],
            },
            CaptureMode::LiveDeferred,
        ),
        (
            SandboxState::Preparing,
            OperationBody::Fork {
                parent: checkpoint_ref(1, Some(2)),
                children: vec![handle(1)],
            },
            CaptureMode::LiveDeferred,
        ),
        (
            SandboxState::Preparing,
            OperationBody::Create {
                config: Box::new(live_config()),
            },
            CaptureMode::LiveDeferred,
        ),
        (
            SandboxState::Running,
            OperationBody::Recover,
            CaptureMode::LiveDeferred,
        ),
        (
            SandboxState::Created,
            OperationBody::Restore {
                target: checkpoint_ref(1, Some(2)),
            },
            CaptureMode::LiveDeferred,
        ),
        (
            SandboxState::Created,
            OperationBody::Stop,
            CaptureMode::LiveDeferred,
        ),
        (
            SandboxState::Stopped,
            OperationBody::Kill,
            CaptureMode::LiveDeferred,
        ),
    ];
    for (state, body, mode) in cases {
        let kind = body.kind();
        let committed_refs: &[CheckpointRef] = if matches!(
            kind,
            OperationKind::Fork | OperationKind::Rollback | OperationKind::Restore
        ) {
            &committed
        } else {
            &[]
        };
        let ctx = context(state, mode, None, committed_refs);
        let error = plan_operation(&ctx, &request(body)).expect_err("must reject");
        match error {
            RuntimeError::InvalidState {
                state: error_state,
                operation,
                ..
            } => {
                assert_eq!(error_state, state);
                assert_eq!(operation, kind);
            }
            other => panic!("unexpected error for {kind:?} in {state:?}: {other:?}"),
        }
    }
}

#[test]
fn busy_returns_busy_and_status_is_read_only() {
    let mut ctx = context(SandboxState::Running, CaptureMode::LiveDeferred, None, &[]);
    ctx.busy = true;
    assert_eq!(
        plan_operation(&ctx, &request(OperationBody::Checkpoint)).unwrap_err(),
        RuntimeError::Busy {
            state: SandboxState::Running
        }
    );
    let status = plan_operation(&ctx, &request(OperationBody::Status)).unwrap();
    assert_eq!(status.to, SandboxState::Running);
    assert!(!status.mutates);
}

#[test]
fn pending_capture_blocks_continue_and_allows_only_retry_or_stop_restore_new_root() {
    let committed = [checkpoint_ref(1, Some(2))];
    let captured = pending_capture(PendingState::Captured, Some(artifact("op-7", 3, 1)));
    let ctx = context(
        SandboxState::Running,
        CaptureMode::LiveDeferred,
        Some(&captured),
        &committed,
    );
    for body in [
        OperationBody::Checkpoint,
        OperationBody::Rollback {
            target: checkpoint_ref(1, Some(2)),
            mode: ResumeMode::Inplace,
        },
        OperationBody::Fork {
            parent: checkpoint_ref(1, Some(2)),
            children: vec![handle(1)],
        },
    ] {
        let error = plan_operation(&ctx, &request(body)).unwrap_err();
        assert!(matches!(
            error,
            RuntimeError::InvalidState { ref reason, .. }
                if reason.contains("invalidate-and-continue is forbidden")
        ));
    }

    // Restore is the dirty-safety "stop and restore last published" action.
    assert_eq!(
        plan_operation(
            &ctx,
            &request(OperationBody::Restore {
                target: checkpoint_ref(1, Some(2)),
            })
        )
        .unwrap()
        .to,
        SandboxState::Restoring
    );

    let ctx = context(
        SandboxState::CapturedPending,
        CaptureMode::LiveDeferred,
        Some(&captured),
        &[],
    );
    let error = plan_operation(&ctx, &request(OperationBody::Stop)).unwrap_err();
    assert!(matches!(error, RuntimeError::InvalidState { .. }));
    let wrong = artifact("op-7", 4, 1);
    let error =
        plan_operation(&ctx, &request(OperationBody::Land { artifact: wrong })).unwrap_err();
    assert!(matches!(error, RuntimeError::InvalidState { .. }));

    let invalidated = pending_capture(PendingState::Invalidated, Some(artifact("op-7", 3, 1)));
    let ctx = context(
        SandboxState::CapturedPending,
        CaptureMode::LiveDeferred,
        Some(&invalidated),
        &[],
    );
    assert_eq!(
        plan_operation(&ctx, &request(OperationBody::Stop))
            .unwrap()
            .to,
        SandboxState::Stopping
    );
    let error = plan_operation(
        &ctx,
        &request(OperationBody::Land {
            artifact: artifact("op-7", 3, 1),
        }),
    )
    .unwrap_err();
    assert!(matches!(error, RuntimeError::InvalidState { .. }));

    let ctx = context(
        SandboxState::CapturedPending,
        CaptureMode::LiveDeferred,
        None,
        &[],
    );
    let error = plan_operation(
        &ctx,
        &request(OperationBody::Land {
            artifact: artifact("op-7", 3, 1),
        }),
    )
    .unwrap_err();
    assert!(matches!(error, RuntimeError::InvalidState { .. }));
}

#[test]
fn fs_only_rejects_fork_and_restore_as_not_implemented() {
    let committed = [checkpoint_ref(1, Some(2))];
    let ctx = context(SandboxState::Running, CaptureMode::FsOnly, None, &committed);
    let error = plan_operation(
        &ctx,
        &request(OperationBody::Fork {
            parent: checkpoint_ref(1, Some(2)),
            children: vec![handle(1)],
        }),
    )
    .unwrap_err();
    assert!(matches!(error, RuntimeError::NotImplemented { .. }));

    let error = plan_operation(
        &ctx,
        &request(OperationBody::Restore {
            target: checkpoint_ref(1, Some(2)),
        }),
    )
    .unwrap_err();
    assert!(matches!(error, RuntimeError::NotImplemented { .. }));
}

#[test]
fn live_fork_and_restore_require_landed_committed_checkpoint() {
    let committed = [checkpoint_ref(1, Some(2)), checkpoint_ref(3, None)];
    let ctx = context(
        SandboxState::Running,
        CaptureMode::LiveDeferred,
        None,
        &committed,
    );
    let error = plan_operation(
        &ctx,
        &request(OperationBody::Fork {
            parent: checkpoint_ref(3, None),
            children: vec![handle(1)],
        }),
    )
    .unwrap_err();
    assert!(matches!(error, RuntimeError::InvalidState { .. }));
    let error = plan_operation(
        &ctx,
        &request(OperationBody::Restore {
            target: checkpoint_ref(3, None),
        }),
    )
    .unwrap_err();
    assert!(matches!(error, RuntimeError::InvalidState { .. }));
    let error = plan_operation(
        &ctx,
        &request(OperationBody::Fork {
            parent: checkpoint_ref(9, Some(9)),
            children: vec![handle(1)],
        }),
    )
    .unwrap_err();
    assert!(matches!(error, RuntimeError::InvalidState { .. }));
}

#[test]
fn request_validation_rejects_malformed_requests() {
    let ctx = context(SandboxState::Running, CaptureMode::LiveDeferred, None, &[]);
    let mut req = request(OperationBody::Checkpoint);
    req.protocol_version = 0;
    assert!(matches!(
        plan_operation(&ctx, &req).unwrap_err(),
        RuntimeError::InvalidRequest { .. }
    ));

    let mut req = request(OperationBody::Checkpoint);
    req.sandbox = handle(0);
    assert!(matches!(
        plan_operation(&ctx, &req).unwrap_err(),
        RuntimeError::InvalidRequest { .. }
    ));

    let deep = artifact("op-7", 3, MAX_PARENT_CHAIN_DEPTH + 1);
    let req = request(OperationBody::Land { artifact: deep });
    assert!(matches!(
        plan_operation(&ctx, &req).unwrap_err(),
        RuntimeError::InvalidRequest { .. }
    ));

    let req = request(OperationBody::Rollback {
        target: CheckpointRef {
            commit: hash(0),
            manifest: Some(hash(2)),
            generation: 1,
        },
        mode: ResumeMode::Inplace,
    });
    assert!(matches!(
        plan_operation(&ctx, &req).unwrap_err(),
        RuntimeError::InvalidRequest { .. }
    ));

    let req = request(OperationBody::Fork {
        parent: checkpoint_ref(1, Some(2)),
        children: Vec::new(),
    });
    assert!(matches!(
        plan_operation(&ctx, &req).unwrap_err(),
        RuntimeError::InvalidRequest { .. }
    ));

    let mut bad = live_config();
    bad.mem.root_guard = None;
    let req = request(OperationBody::Create {
        config: Box::new(bad),
    });
    assert!(matches!(
        plan_operation(&ctx, &req).unwrap_err(),
        RuntimeError::InvalidRequest { .. }
    ));
}

#[test]
fn checkpoint_land_rollback_restore_and_fork_receipts_validate() {
    let compat = RuntimeCompat::new("firecracker", "1.14.0", 1 << 30, 2, "machine");
    let pending_receipt = CheckpointReceipt {
        op_id: operation_id(),
        sandbox: handle(1),
        state: SandboxState::CapturedPending,
        commit: None,
        tree_root: hash(10),
        manifest: Some(hash(3)),
        manifest_depth: Some(0),
        runtime_snapshot_ref: None,
        runtime_compat: None,
        watermark: CheckpointWatermark::Captured,
        timings: CheckpointTimings::default(),
        lineage_advanced: false,
    };
    pending_receipt.validate(CaptureMode::LiveDeferred).unwrap();

    let published = CheckpointReceipt {
        commit: Some(hash(4)),
        state: SandboxState::CapturedLanded,
        manifest_depth: Some(1),
        runtime_snapshot_ref: Some(hash(3)),
        runtime_compat: Some(compat.clone()),
        watermark: CheckpointWatermark::Published,
        lineage_advanced: true,
        ..pending_receipt.clone()
    };
    published.validate(CaptureMode::LiveDeferred).unwrap();

    let mut bad = published.clone();
    bad.runtime_snapshot_ref = Some(hash(9));
    assert!(bad.validate(CaptureMode::LiveDeferred).is_err());

    let mut bad = published.clone();
    bad.lineage_advanced = true;
    bad.commit = None;
    bad.watermark = CheckpointWatermark::Captured;
    assert!(bad.validate(CaptureMode::LiveDeferred).is_err());

    let fs_only = CheckpointReceipt {
        op_id: operation_id(),
        sandbox: handle(1),
        state: SandboxState::Running,
        commit: Some(hash(4)),
        tree_root: hash(10),
        manifest: None,
        manifest_depth: None,
        runtime_snapshot_ref: None,
        runtime_compat: None,
        watermark: CheckpointWatermark::Published,
        timings: CheckpointTimings::default(),
        lineage_advanced: true,
    };
    fs_only.validate(CaptureMode::FsOnly).unwrap();
    let mut bad = fs_only.clone();
    bad.manifest = Some(hash(3));
    assert!(bad.validate(CaptureMode::FsOnly).is_err());

    let land = LandReceipt {
        op_id: operation_id(),
        sandbox: handle(1),
        state: SandboxState::CapturedLanded,
        captured_manifest: hash(3),
        landed_manifest: hash(3),
        manifest_depth: 1,
        watermark: CheckpointWatermark::Landed,
    };
    land.validate().unwrap();
    let mut bad = land;
    bad.landed_manifest = hash(9);
    assert!(bad.validate().is_err());

    let token = ResumeToken::new("resume-1").unwrap();
    let rollback = RollbackReceipt {
        op_id: operation_id(),
        sandbox: handle(1),
        state: SandboxState::Running,
        target_commit: hash(4),
        target_manifest: Some(hash(3)),
        mode: ResumeMode::Inplace,
        generation: 1,
        resume_token: token.clone(),
        timings: RecoveryTimings::default(),
    };
    rollback.validate().unwrap();

    let restore = RestoreReceipt {
        op_id: operation_id(),
        sandbox: handle(1),
        state: SandboxState::Running,
        target_commit: hash(4),
        target_manifest: Some(hash(3)),
        mode: ResumeMode::Restore,
        generation: 2,
        resume_token: token,
        timings: RecoveryTimings::default(),
    };
    restore.validate().unwrap();
    let mut bad = restore;
    bad.mode = ResumeMode::Inplace;
    assert!(bad.validate().is_err());
    bad.mode = ResumeMode::Restore;
    bad.target_manifest = None;
    assert!(bad.validate().is_err());

    let fork = ForkReceipt {
        op_id: operation_id(),
        sandbox: handle(1),
        state: SandboxState::Running,
        parent_checkpoint: checkpoint_ref(1, Some(2)),
        children: vec![
            ChildForkResult {
                handle: handle(1),
                outcome: ChildForkOutcome::Loaded {
                    resume_token: ResumeToken::new("child-1").unwrap(),
                },
                load_us: 100,
            },
            ChildForkResult {
                handle: handle(2),
                outcome: ChildForkOutcome::Failed {
                    error: Box::new(RuntimeError::ChildExited {
                        child: 2,
                        status: 137,
                    }),
                },
                load_us: 0,
            },
        ],
        family_serve: Some(FamilyServeIdentity {
            serve_id: "serve-1".into(),
            manifest: hash(2),
        }),
        timings_us: 500,
    };
    fork.validate().unwrap();
    let mut bad = fork;
    bad.children.clear();
    assert!(bad.validate().is_err());
}

#[test]
fn structured_errors_never_report_commitment_and_define_cleanup() {
    let cases: Vec<(RuntimeError, &str, CleanupPolicy)> = vec![
        (
            RuntimeError::Busy {
                state: SandboxState::Running,
            },
            "busy",
            CleanupPolicy::NoStateChange,
        ),
        (
            RuntimeError::InvalidState {
                state: SandboxState::Running,
                operation: OperationKind::Checkpoint,
                reason: "x".into(),
            },
            "invalid_state",
            CleanupPolicy::NoStateChange,
        ),
        (
            RuntimeError::WriterLeaseHeld {
                detail: "held".into(),
            },
            "writer_lease_held",
            CleanupPolicy::ConfirmLeaseRelease,
        ),
        (
            RuntimeError::GuestQuiesceFailed {
                detail: "quiesce".into(),
            },
            "guest_quiesce_failed",
            CleanupPolicy::BestEffortResumeFence,
        ),
        (
            RuntimeError::DirtyTrackingUnavailable {
                detail: "dirty".into(),
            },
            "dirty_tracking_unavailable",
            CleanupPolicy::BestEffortResumeFence,
        ),
        (
            RuntimeError::PrefaultUnsafe {
                detail: "prefault".into(),
            },
            "prefault_unsafe",
            CleanupPolicy::BestEffortResumeFence,
        ),
        (
            RuntimeError::SwapProofUnavailable {
                phase: agentvfs::sandbox_runtime::RootProofPhase::PreCapture,
                failure: SwapProofFailure::MissingProof {
                    phase: agentvfs::sandbox_runtime::RootProofPhase::PreCapture,
                },
            },
            "swap_proof_unavailable",
            CleanupPolicy::BestEffortResumeFence,
        ),
        (
            RuntimeError::SwapProofUnavailable {
                phase: agentvfs::sandbox_runtime::RootProofPhase::PostCapture,
                failure: SwapProofFailure::NotClean {
                    source: SwapProofSource::GlobalMeminfo,
                    used_kib: 1,
                },
            },
            "swap_proof_unavailable",
            CleanupPolicy::DiscardRootCaptureResumeFence,
        ),
        (
            RuntimeError::PostFetchUncertain {
                detail: "uncertain".into(),
            },
            "post_fetch_uncertain",
            CleanupPolicy::RetainPendingSameArtifactOrStopRestore,
        ),
        (
            RuntimeError::LandFailed {
                store_consistent: StoreConsistent,
            },
            "land_failed",
            CleanupPolicy::RetainPendingSameArtifactOrStopRestore,
        ),
        (
            RuntimeError::PublishConflict {
                expected_old: None,
                current: Some(hash(1)),
            },
            "publish_conflict",
            CleanupPolicy::RetainPendingSameArtifactOrStopRestore,
        ),
        (
            RuntimeError::UffdRegistrationFailed {
                detail: "uffd".into(),
            },
            "uffd_registration_failed",
            CleanupPolicy::AbortRestoreKeepPublished,
        ),
        (
            RuntimeError::ChildExited {
                child: 1,
                status: 137,
            },
            "child_exited",
            CleanupPolicy::IsolateAndReapChild,
        ),
        (
            RuntimeError::Timeout {
                phase: "ready".into(),
                timeout_ms: 1000,
            },
            "timeout",
            CleanupPolicy::FenceAndReport,
        ),
        (
            RuntimeError::NotImplemented {
                feature: "fork".into(),
            },
            "not_implemented",
            CleanupPolicy::NoStateChange,
        ),
        (
            RuntimeError::InvalidRequest { reason: "x".into() },
            "invalid_request",
            CleanupPolicy::NoStateChange,
        ),
    ];
    for (error, kind, cleanup) in cases {
        assert!(!error.committed());
        assert!(!error.lineage_advanced());
        assert_eq!(error.cleanup(), cleanup);
        let value = serde_json::to_value(&error).unwrap();
        assert_eq!(value["kind"], json!(kind));
        assert!(value.get("lineage_advanced").is_none());
    }
}

#[test]
fn runtime_response_contains_receipt_or_structured_error() {
    let lifecycle = Receipt::Lifecycle(agentvfs::sandbox_runtime::LifecycleReceipt {
        op_id: operation_id(),
        sandbox: handle(1),
        operation: OperationKind::Start,
        state: SandboxState::Running,
    });
    let ok = agentvfs::sandbox_runtime::RuntimeResponse::Ok {
        op_id: operation_id(),
        receipt: Box::new(lifecycle),
    };
    let ok_value = serde_json::to_value(&ok).unwrap();
    assert_eq!(ok_value["status"], json!("ok"));
    let error = agentvfs::sandbox_runtime::RuntimeResponse::Error {
        op_id: operation_id(),
        error: RuntimeError::Busy {
            state: SandboxState::Running,
        },
    };
    let error_value = serde_json::to_value(&error).unwrap();
    assert_eq!(error_value["status"], json!("error"));
    assert_eq!(error_value["error"]["kind"], json!("busy"));
}
